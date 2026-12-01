// Settings › Providers and the first-run setup wizard (desktop owner only).
// Uses `api`, `$`, `el`, `android`, `connectAccount`, `renderAccounts`, `loadSignIn` from app.js. Every API string goes in via textContent.

const CAPS = { stt: "Speech-to-text", llm: "Meeting notes" };
const CAP_TITLE = { stt: "Transcripts", llm: "Notes" };
const CAP_HELP = { stt: "Turns each recording into text", llm: "Writes the summary, to-dos and title" };
let settings = null;

const jsonPost = (path, body, method = "POST") =>
  api(path, { method, headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });

async function loadSettings() {
  settings = await api("/api/settings");
  return settings;
}

const provider = (vendor) => settings.providers.find((p) => p.vendor === vendor);
const label = (vendor) => provider(vendor)?.label || vendor;

// Where a key comes from stays out of sight unless it matters (Remove key says it).
function keyLine(p) {
  const k = p.key;
  if (p.vendor === "local_cli") return k.configured ? "Found on this computer" : "Claude or Codex isn't installed on this computer";
  if (p.vendor === "local_whisper") return k.configured ? `Ready offline (${k.detail || "faster-whisper"})` : "Install Python faster-whisper to run offline";
  if (!p.needs_key) return "No key needed";
  if (!k.configured) return `Paste a key from your ${p.label} account to use it.`;
  if (k.source === "saved") return `Key saved ${k.masked}`;
  return `Key found on this computer ${k.masked}`;
}

function testLine(result) {
  if (!result) return null;
  return el("span", { class: result.ok ? "pill ok" : "pill bad" },
    `${result.ok ? "Working" : "Didn't work"} · ${result.message}`);
}

function statusPill(p) {
  if (p.unavailable) return el("span", { class: "pill" }, "Not available");
  const tests = Object.values(p.tests || {});
  if (tests.some((t) => !t.ok)) return el("span", { class: "pill bad" }, "Not working");
  if (tests.some((t) => t.ok)) return el("span", { class: "pill ok" }, "Working");
  if (p.key.configured) return p.needs_key ? el("span", { class: "pill ok" }, "Key saved") : null; // the card says "Found on this computer"
  return el("span", { class: "pill" }, p.needs_key ? "No key yet" : "Not installed");
}

// ---------- Model lists, live from each provider's models endpoint ----------
// lists[vendor]: the last answer of /api/providers/{vendor}/models (see model-options.js).
const lists = {};
const listLoads = {};
const listWatchers = {};

function fetchModelList(vendor, refresh = true) {
  if (listLoads[vendor]) return listLoads[vendor];
  listLoads[vendor] = api(`/api/providers/${encodeURIComponent(vendor)}/models?refresh=${refresh}`)
    .catch((err) => ({ vendor, source: "none", endpoint: null, error: err.message, models: [], unclassified: 0 }))
    .then((list) => {
      lists[vendor] = list;
      delete listLoads[vendor];
      listWatchers[vendor]?.forEach((draw) => draw());
      return list;
    });
  listWatchers[vendor]?.forEach((draw) => draw());
  return listLoads[vendor];
}

const listedVendors = () => settings.providers.filter((p) => (p.models.stt || p.models.llm) && !p.unavailable).map((p) => p.vendor);
const refreshAllLists = () => Promise.all(listedVendors().map((v) => fetchModelList(v, true)));

// A real <select> of every model the provider lists, with Refresh and where the list came from.
function modelPicker(vendor, cap, value, onChange) {
  let current = value;
  let attached = false;
  const select = el("select", { class: "input model-select", "aria-label": `${CAPS[cap]} model (${label(vendor)})` });
  const refresh = el("button", { type: "button", class: "btn ghost model-refresh", "aria-label": `Refresh ${label(vendor)}'s model list` }, "Refresh");
  const status = el("small", { class: "muted model-status", role: "status" });
  const wrap = el("span", { class: "model-field" }, el("span", { class: "model-row" }, select, refresh), status);
  const draw = () => {
    if (!wrap.isConnected && attached) return listWatchers[vendor].delete(draw);
    if (wrap.isConnected) attached = true;
    const loading = !!listLoads[vendor];
    const { status: text, notices, groups } = modelOptions(lists[vendor] ?? null, cap, current);
    select.replaceChildren(
      ...notices.map((n) => el("option", { value: "", disabled: true }, n)),
      ...groups.map((g) => el("optgroup", { label: `${g.label} (${g.options.length})` },
        ...g.options.map((o) => el("option", { value: o.value, selected: o.selected }, o.label)))));
    if (current) select.value = current;
    else select.selectedIndex = 0;
    status.textContent = loading && lists[vendor] ? `Refreshing… · ${text}` : text;
    refresh.disabled = loading;
  };
  select.addEventListener("change", () => {
    current = select.value;
    onChange?.(current);
  });
  refresh.addEventListener("click", () => fetchModelList(vendor, true));
  (listWatchers[vendor] ||= new Set()).add(draw);
  if (lists[vendor] === undefined && !listLoads[vendor]) fetchModelList(vendor, true);
  draw();
  wrap.model = () => current;
  return wrap;
}

// Key box with Test (and Save/Remove in Settings). A typed key is tested as-is and saved only if it passes.
function keyBox(p, cap, { getModel, manage = false, testOnly = false, onChange } = {}) {
  const line = el("p", { class: "muted key-line" }, keyLine(p));
  const result = el("p", { class: "test-result", role: "status" }, testLine(p.tests?.[cap]));
  const box = el("div", { class: "key-box" }, testOnly ? null : line);
  let input = null;
  if (p.needs_key && !testOnly) {
    input = el("input", { type: "password", class: "input", autocomplete: "off", spellcheck: "false",
      placeholder: p.key.configured ? "Paste a new key to replace it" : `Paste your ${p.label} API key`,
      "aria-label": `${p.label} API key` });
    box.append(input);
  }
  const refresh = async (data) => {
    settings = data || (await loadSettings());
    const fresh = provider(p.vendor);
    Object.assign(p, fresh);
    line.textContent = keyLine(fresh);
    onChange?.();
  };
  const buttons = el("div", { class: "controls" });
  // Nothing to check but a key; a provider without one (Claude or Codex) is looked for again.
  const test = el("button", { type: "button", class: p.needs_key ? "btn primary" : "btn" }, p.needs_key ? "Check key" : "Check again");
  test.addEventListener("click", async () => {
    test.disabled = true;
    result.replaceChildren(el("span", { class: "pill" }, "Checking…"));
    try {
      const body = { capability: cap, vendor: p.vendor, model: getModel?.() || null };
      if (input?.value.trim()) body.api_key = input.value.trim();
      const r = await jsonPost("/api/providers/test", body);
      if (r.ok && input) input.value = "";
      box.failedKey = r.ok ? null : body.api_key;
      result.replaceChildren(testLine(r), r.ok && body.api_key ? " Key saved." : "");
      await refresh();
    } catch (err) {
      result.replaceChildren(el("span", { class: "pill bad" }, err.message));
    } finally {
      test.disabled = false;
    }
  });
  if (!p.unavailable) buttons.append(test);
  if (manage && p.needs_key) {
    const save = el("button", { type: "button", class: "btn" }, "Save key");
    save.addEventListener("click", async () => {
      if (!input.value.trim()) return input.focus();
      try {
        const data = await jsonPost("/api/providers/key", { vendor: p.vendor, api_key: input.value.trim() });
        input.value = "";
        result.replaceChildren(el("span", { class: "pill" }, "Key saved. Press Check key to make sure it works."));
        await refresh(data);
      } catch (err) {
        result.replaceChildren(el("span", { class: "pill bad" }, err.message));
      }
    });
    const remove = el("button", { type: "button", class: "btn ghost" }, "Remove key");
    remove.addEventListener("click", async () => {
      try {
        const data = await jsonPost("/api/providers/key", { vendor: p.vendor }, "DELETE");
        await refresh(data);
        const k = provider(p.vendor).key;
        result.replaceChildren(el("span", { class: "pill" }, k.configured
          ? `Removed here, but VX Scribe still finds another copy of this key on this computer (${k.path || "in a system setting"}). Remove that one too to stop using it.`
          : "Key removed."));
      } catch (err) {
        result.replaceChildren(el("span", { class: "pill bad" }, err.message));
      }
    });
    buttons.append(save, remove);
  }
  box.append(buttons, result);
  box.saveTyped = async () => {
    // Skip a key whose Test just failed: the server never saved it, and Next must not either.
    if (!input?.value.trim() || input.value.trim() === box.failedKey) return;
    await jsonPost("/api/providers/key", { vendor: p.vendor, api_key: input.value.trim() });
    input.value = "";
  };
  return box;
}

// OAuth app ("client") a Connect button signs in with. Saved values come back masked only.
const CLIENT_LABEL = { google: "Google", microsoft: "Microsoft", zoom: "Zoom" };
const CLIENT_SOURCE = { environment: "set on this computer", saved: "saved", built_in: "built in" };
const clientState = (s) => (!s?.configured ? "not set" : `${CLIENT_SOURCE[s.source] || s.source}${s.masked ? ` ${s.masked}` : ""}`);

function clientBox(c, onChange) {
  const name = CLIENT_LABEL[c.provider];
  const line = el("p", { class: "muted key-line" });
  const draw = (cur) => {
    line.textContent = `Client ID ${clientState(cur.client_id)}` +
      (cur.client_secret ? ` · Client secret ${clientState(cur.client_secret)}` : "");
  };
  draw(c);
  const field = (label, type) => el("input", { type, class: "input", autocomplete: "off", spellcheck: "false",
    placeholder: label, "aria-label": `${name} ${label}` });
  const id = field("Client ID", "text");
  const secret = c.client_secret ? field("Client secret", "password") : null;
  const result = el("p", { class: "test-result", role: "status" });
  const done = (data, msg) => {
    settings = data;
    draw(settings.oauth_clients.find((x) => x.provider === c.provider));
    result.replaceChildren(el("span", { class: "pill" }, msg));
    onChange?.();
  };
  const save = el("button", { type: "button", class: "btn primary" }, "Save");
  save.addEventListener("click", async () => {
    if (!id.value.trim()) return id.focus();
    try {
      const data = await jsonPost("/api/accounts/client",
        { provider: c.provider, client_id: id.value.trim(), client_secret: secret?.value.trim() || null });
      id.value = "";
      if (secret) secret.value = "";
      done(data, `Saved. You can now use Connect ${name}.`);
    } catch (err) {
      result.replaceChildren(el("span", { class: "pill bad" }, err.message));
    }
  });
  const remove = el("button", { type: "button", class: "btn ghost" }, "Remove");
  remove.addEventListener("click", async () => {
    try {
      done(await jsonPost("/api/accounts/client", { provider: c.provider }, "DELETE"), "Removed.");
    } catch (err) {
      result.replaceChildren(el("span", { class: "pill bad" }, err.message));
    }
  });
  return el("article", { class: "provider" },
    el("div", { class: "provider-head" }, el("h3", {}, `${name} sign-in app`)),
    el("div", { class: "key-box" }, line, id, secret, el("div", { class: "controls" }, save, remove), result));
}

function renderClients() {
  $("clients-list").replaceChildren(...(settings.oauth_clients || []).map((c) => clientBox(c)));
}

// ---------- Settings page ----------

function renderDefaults() {
  const form = $("defaults-form");
  form.replaceChildren(...Object.keys(CAPS).map((cap) => {
    const current = settings[cap];
    const saved = () => settings[cap]; // the latest save, not the one this row was drawn with
    const options = settings.providers.filter((p) => p.models[cap] && !p.unavailable);
    let model = current.model;
    const select = el("select", { class: "input", "aria-label": `${CAPS[cap]} provider` },
      ...options.map((p) => el("option", { value: p.vendor, selected: p.vendor === current.vendor }, p.label)));
    const field = el("span", { class: "row-model" });
    const status = el("span", { class: "muted small row-status", role: "status" });
    const persist = async () => {
      try {
        settings = await jsonPost("/api/settings", { [cap]: { vendor: select.value, model } });
        const p = provider(select.value);
        status.textContent = `Saved. Your next recording uses ${label(select.value)}.` +
          (p?.needs_key && !p.key.configured ? ` Add a ${label(select.value)} key under AI providers below.` : "");
        renderProviders();
        renderSummary();
      } catch (err) {
        status.textContent = err.message;
      }
    };
    // Picking a service or a model saves at once.
    const drawModel = () => field.replaceChildren(el("span", { class: "field-label" }, "Model"), modelPicker(select.value, cap, model, (v) => {
      model = v;
      persist();
    }));
    select.addEventListener("change", () => {
      model = select.value === saved().vendor ? saved().model : provider(select.value).models[cap];
      drawModel();
      persist();
    });
    drawModel();
    return el("div", { class: "default-row" },
      el("div", { class: "row-label" }, el("strong", {}, CAP_TITLE[cap]), el("span", { class: "muted small" }, CAP_HELP[cap])),
      el("label", { class: "row-provider" }, el("span", { class: "field-label" }, "Service"), select), field, status);
  }), el("hr", { class: "rule" }), hostNameRow(), autoDetectRow());
}

// Record a meeting without a press when one starts; stop when it ends.
function autoDetectRow() {
  const box = el("input", { type: "checkbox", id: "auto-detect", checked: !!settings.auto_detect_meetings });
  const status = el("span", { class: "muted small row-status", role: "status" });
  box.addEventListener("change", async () => {
    try {
      settings = await jsonPost("/api/settings", { auto_detect_meetings: box.checked });
      status.textContent = settings.auto_detect_meetings
        ? "On. Calls are recorded from start to end by themselves."
        : "Off. Press Start recording yourself.";
      if (typeof renderAutoRecordBar === "function") renderAutoRecordBar(settings);
    } catch (err) {
      box.checked = !box.checked;
      status.textContent = err.message;
    }
  });
  return el("div", { class: "default-row" },
    el("div", { class: "row-label" }, el("strong", {}, "Record calls automatically"), el("span", { class: "muted small" }, "Zoom, Teams, Google Meet and Webex")),
    el("label", { class: "check row-provider" }, box, " Start and stop with the call"), el("span"), status);
}

// What notes call the person recording (Channel 0). Empty: "the host".
function hostNameRow() {
  const input = el("input", { class: "input", type: "text", maxlength: "80", value: settings.host_name || "",
    placeholder: "Your first name", "aria-label": "Your name in meeting notes" });
  const status = el("span", { class: "muted small row-status", role: "status" });
  const save = el("button", { type: "button", class: "btn", onclick: async () => {
    try {
      settings = await jsonPost("/api/settings", { host_name: input.value });
      status.textContent = settings.host_name ? `Saved. Notes call you ${settings.host_name}.` : "Saved. Notes call you “the host”.";
    } catch (err) {
      status.textContent = err.message;
    }
  } }, "Save name");
  input.addEventListener("keydown", (e) => e.key === "Enter" && save.click());
  // Same columns as the provider rows above: label, field, (button), status.
  return el("div", { class: "default-row" },
    el("div", { class: "row-label" }, el("strong", {}, "Your name"), el("span", { class: "muted small" }, "How the notes refer to you")),
    input, el("span", { class: "row-model" }, save), status);
}

// The providers in use, or with a key, come first; the rest wait under "More providers".
const shownFirst = (p) => !p.unavailable && (Object.keys(CAPS).some((c) => settings[c].vendor === p.vendor) || p.key.configured);

function renderProviders() {
  const wasOpen = $("providers-list").querySelector("details.more-providers")?.open;
  const cards = settings.providers.map((p) => {
    const caps = Object.keys(CAPS).filter((c) => p.models[c]);
    const pill = el("span", {}, statusPill(p));
    const changed = () => {
      pill.replaceChildren(...[statusPill(provider(p.vendor))].filter(Boolean));
      renderSummary();
    };
    const inUse = caps.some((c) => settings[c].vendor === p.vendor);
    const card = el("article", { class: `provider${inUse ? " in-use" : ""}` },
      el("div", { class: "provider-head" },
        el("h3", {}, p.label), pill,
        el("span", { class: "tags" }, ...caps.map((c) => el("span", { class: `tag${settings[c].vendor === p.vendor ? " on" : ""}` },
          CAP_TITLE[c], settings[c].vendor === p.vendor ? " · in use" : "")))));
    if (p.unavailable) {
      card.append(el("p", { class: "muted small" }, p.unavailable));
      return card;
    }
    const models = el("details", { class: "models" }, el("summary", {}, "Models"));
    const boxes = [];
    caps.forEach((cap, i) => {
      const isDefault = settings[cap].vendor === p.vendor;
      const picker = modelPicker(p.vendor, cap, isDefault ? settings[cap].model : p.models[cap]);
      const getModel = () => picker.model();
      const status = el("span", { class: "muted", role: "status" });
      const use = el("button", { type: "button", class: "btn ghost" }, `Use for ${CAP_TITLE[cap].toLowerCase()}`);
      use.addEventListener("click", async () => {
        try {
          settings = await jsonPost("/api/settings", { [cap]: { vendor: p.vendor, model: getModel() } });
          renderDefaults();
          renderProviders();
          renderSummary();
        } catch (err) {
          status.textContent = err.message;
        }
      });
      models.append(el("p", { class: "cap-label" }, `Model for ${CAP_TITLE[cap].toLowerCase()}`), picker,
        el("div", { class: "controls" }, use, status));
      // One key box per provider manages the key; extra capabilities only get their own Test.
      const box = keyBox(p, cap, { getModel, manage: i === 0, testOnly: i > 0, onChange: () => {
        changed();
        fetchModelList(p.vendor, true); // a new key: fetch its list
      } });
      if (i === 0) boxes.push(box);
      else models.append(box);
    });
    card.append(...boxes, models);
    return card;
  });
  const first = cards.filter((_, i) => shownFirst(settings.providers[i]));
  const rest = cards.filter((_, i) => !shownFirst(settings.providers[i]));
  $("providers-list").replaceChildren(...first, ...(rest.length
    ? [el("details", { class: "more-providers", open: wasOpen },
        el("summary", {}, `More providers (${rest.length})`),
        el("div", { class: "providers" }, ...rest))]
    : []));
}

function renderSummary() {
  if (!settings) return;
  const s = settings;
  $("providers-summary").replaceChildren(
    el("span", { class: "summary-line" }, el("span", { class: "muted" }, "Transcripts "), label(s.stt.vendor)),
    el("span", { class: "summary-line" }, el("span", { class: "muted" }, "Notes "), label(s.llm.vendor)));
  renderReadiness(s.readiness);
}

// What a recording made now still lacks, and what happens to it meanwhile.
// What fixes each missing item (matched on settings.rs readiness wording).
function fixFor(m) {
  if (/sign-in app/.test(m)) return ["Open sign-in settings", async () => { await showSettings(); $("settings-advanced").open = true; $("settings-advanced").scrollIntoView({ block: "start" }); }];
  if (/Google account/.test(m)) return ["Connect Google", () => connectAccount("google", $("accounts-status"))];
  if (/API key/.test(m)) return ["Add the key", showSettings];
  return null;
}

function renderReadiness(r) {
  const panel = $("readiness-panel");
  panel.hidden = !r || r.ready || android || isDevice;
  if (panel.hidden) return;
  $("readiness-missing").replaceChildren(...r.missing.map((m) => {
    const fix = fixFor(m);
    return el("li", {}, el("span", { class: "grow" }, m),
      fix ? el("button", { type: "button", class: "btn small-btn", onclick: fix[1] }, fix[0]) : null);
  }));
  $("readiness-now").textContent = r.recording_now;
}

async function showSettings() {
  $("view-meeting").hidden = true;
  if (location.hash) history.replaceState(null, "", location.pathname + location.search);
  $("view-home").hidden = true;
  $("view-settings").hidden = false;
  $("nav-home").removeAttribute("aria-current");
  $("nav-settings").setAttribute("aria-current", "page");
  await loadSettings();
  // Every time Settings opens, each provider's list is fetched live (pickers show it as it lands).
  refreshAllLists();
  renderDefaults();
  renderProviders();
  renderClients();
  // Readiness points at Settings › Sign-in apps when Connect Google cannot start: show it open.
  if (settings.readiness?.google_sign_in_app === false) $("settings-advanced").open = true;
}

function showHome() {
  $("view-meeting").hidden = true;
  if (location.hash) history.replaceState(null, "", location.pathname + location.search);
  $("view-settings").hidden = true;
  $("view-home").hidden = false;
  $("nav-settings").removeAttribute("aria-current");
  $("nav-home").setAttribute("aria-current", "page");
}

async function refreshModels(status) {
  status.textContent = "Refreshing…";
  const answers = await refreshAllLists();
  const line = (l) => `${label(l.vendor)}: ${l.source === "live" ? `${l.models.length} models` : l.source === "cache" ? "couldn't refresh, kept the last list" : l.source === "documented" ? `${l.models.length} models` : l.source === "fixed" ? "up to date" : l.error}`;
  status.textContent = answers.map(line).join(" · ");
}

// ---------- Setup wizard ----------

const wizard = { step: 0, stt: null, llm: null, profile: "personal", domains: "", boxes: {} };

function choiceList(cap, selected, onPick) {
  const name = `pick-${cap}`;
  return el("div", { class: "choices", role: "radiogroup" }, ...settings.providers
    .filter((p) => p.models[cap])
    .map((p) => el("label", { class: `choice${p.unavailable ? " disabled" : ""}` },
      el("input", { type: "radio", name, value: p.vendor, checked: p.vendor === selected, disabled: !!p.unavailable,
        onchange: () => onPick(p.vendor) }),
      el("span", {}, el("strong", {}, p.label),
        el("small", { class: "muted" }, p.unavailable || keyLine(p))))));
}

function providerStep(cap, intro) {
  const pick = wizard[cap];
  const p = provider(pick.vendor);
  const body = el("div", {}, el("p", { class: "muted" }, intro),
    choiceList(cap, pick.vendor, (v) => {
      wizard[cap] = { vendor: v, model: v === settings[cap].vendor ? settings[cap].model : provider(v).models[cap] };
      renderWizard();
    }));
  const model = modelPicker(pick.vendor, cap, pick.model, (v) => (wizard[cap].model = v));
  const row = el("details", { class: "models" }, el("summary", {}, "Model (optional)"), model);
  const box = keyBox(p, cap, { getModel: () => wizard[cap].model, onChange: () => fetchModelList(pick.vendor, true) });
  wizard.boxes[cap] = box;
  body.append(box, row);
  return body;
}

async function accountsStep() {
  const status = el("p", { class: "muted", role: "status" });
  const list = el("ul", { class: "list" });
  // Same refresh as the Recorder page, for as long as this step is on screen.
  let shown = false;
  const refresh = () => {
    if (list.isConnected) shown = true;
    else if (shown) return clearInterval(poll);
    renderAccounts(list, status);
    loadSignIn(status);
  };
  const poll = setInterval(refresh, 3000);
  refresh();
  const btn = (provider, text) => el("button", { type: "button", class: "btn", onclick: () => connectAccount(provider, status) }, text);
  return el("div", {},
    el("p", { class: "muted" }, "Connect Google or Microsoft so meetings get their names from your calendar and your notes are saved to Google Drive. Add as many accounts as you use, or skip this and do it later from the Recorder page."),
    settings?.readiness?.google_sign_in_app === false
      ? el("p", { class: "note warn" }, "Connect Google isn't set up in this copy of VX Scribe yet. Add a Google sign-in app in Settings › Advanced › Sign-in apps, then connect.")
      : null,
    el("div", { class: "controls" }, btn("google", "Connect Google"), btn("microsoft", "Connect Microsoft")),
    status, list);
}

function routingStep() {
  const opt = (value, title, text) => el("label", { class: "choice" },
    el("input", { type: "radio", name: "route", value, checked: wizard.profile === value,
      onchange: () => (wizard.profile = value) }),
    el("span", {}, el("strong", {}, title), el("small", { class: "muted" }, text)));
  const domains = el("input", { type: "text", class: "input", value: wizard.domains, spellcheck: "false",
    "aria-label": "Work email domains", placeholder: "yourcompany.com",
    oninput: (e) => (wizard.domains = e.target.value) });
  return el("div", {},
    el("p", { class: "muted" }, "When VX Scribe can't tell from your calendar, where should a meeting's notes go?"),
    el("div", { class: "choices" },
      opt("personal", "Personal account", "Most meetings are personal."),
      opt("work", "Work account", "Most meetings are for work.")),
    el("label", { class: "field" }, el("span", { class: "field-label" }, "Your work email domain (optional)"), domains,
      el("small", { class: "muted" }, "Meetings with people from these domains always count as work. Separate several with commas.")));
}

async function finishStep() {
  const route = wizard.profile === "personal" ? "Your personal account" : "Your work account";
  await loadSettings(); // keys and accounts saved in the earlier steps
  const r = settings.readiness;
  return el("div", {},
    el("p", { class: "muted" }, "Press Finish to save. You can change any of this later in Settings."),
    el("dl", { class: "facts" },
      el("dt", {}, "Transcripts"), el("dd", {}, label(wizard.stt.vendor)),
      el("dt", {}, "Notes"), el("dd", {}, label(wizard.llm.vendor)),
      el("dt", {}, "Notes go to"), el("dd", {}, route)),
    ...(r && !r.ready
      ? [el("p", {}, el("strong", {}, "Still to do:")),
        el("ul", { class: "list checklist" }, ...r.missing.map((m) => el("li", {}, m))),
        el("p", { class: "note warn" }, r.recording_now)]
      : [el("p", { class: "note ok" }, r?.recording_now || "")]));
}

const STEPS = [
  ["Who writes the transcript?", () => providerStep("stt", "VX Scribe sends your recording to one of these services to turn speech into text. Pick one you have a key for and paste the key below.")],
  ["Who writes the notes?", () => providerStep("llm", "This service reads the transcript and writes the summary, the to-dos and a title.")],
  ["Connect your calendar and Drive", accountsStep],
  ["Work or personal?", routingStep],
  ["All set", finishStep],
];

async function renderWizard() {
  const [title, render] = STEPS[wizard.step];
  $("wizard-step").textContent = `Step ${wizard.step + 1} of ${STEPS.length}`;
  $("wizard-title").textContent = title;
  $("wizard-body").replaceChildren(await render());
  $("wizard-back").hidden = wizard.step === 0;
  $("wizard-next").textContent = wizard.step === STEPS.length - 1 ? "Finish" : "Next";
}

async function openWizard() {
  await loadSettings();
  Object.assign(wizard, {
    step: 0,
    stt: { ...settings.stt },
    llm: { ...settings.llm },
    profile: settings.default_profile === "work" ? "work" : "personal",
    domains: settings.work_domains.join(", "),
    boxes: {},
  });
  await renderWizard();
  if (!$("wizard").open) $("wizard").showModal();
}

$("wizard-next").addEventListener("click", async () => {
  const next = $("wizard-next");
  next.disabled = true;
  try {
    const cap = ["stt", "llm"][wizard.step];
    if (cap) await wizard.boxes[cap]?.saveTyped(); // a key typed but never tested still gets saved
    if (wizard.step < STEPS.length - 1) {
      wizard.step += 1;
      await renderWizard();
      return;
    }
    settings = await jsonPost("/api/settings", {
      stt: wizard.stt,
      llm: wizard.llm,
      default_profile: wizard.profile,
      work_domains: wizard.domains.split(","),
    });
    $("wizard").close();
    renderSummary();
    if (!$("view-settings").hidden) showSettings();
  } catch (err) {
    $("wizard-body").append(el("p", { class: "pill bad" }, err.message));
  } finally {
    next.disabled = false;
  }
});
$("wizard-back").addEventListener("click", () => {
  wizard.step = Math.max(0, wizard.step - 1);
  renderWizard();
});
$("wizard-close").addEventListener("click", () => $("wizard").close());

if (!android) {
  $("nav-settings").addEventListener("click", showSettings);
  $("btn-open-settings").addEventListener("click", showSettings);
  $("nav-home").addEventListener("click", showHome);
  $("btn-run-setup").addEventListener("click", openWizard);
  $("btn-readiness-setup").addEventListener("click", openWizard);
  $("btn-readiness-settings").addEventListener("click", showSettings);
  $("btn-refresh-models").addEventListener("click", () => refreshModels($("refresh-status")));
  loadSettings()
    .then((s) => {
      renderSummary();
      if (s.first_run) openWizard();
    })
    .catch(() => {
      // A daemon without the Settings API (older build): keep the page usable without it.
      $("owner-nav").hidden = true;
      $("providers-panel").hidden = true;
    });
}

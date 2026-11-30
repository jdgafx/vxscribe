// Settings › Providers and the first-run setup wizard (desktop owner only).
// Uses `api`, `$`, `el`, `android`, `connectAccount`, `renderAccounts`, `loadSignIn` from app.js. Every API string goes in via textContent.

const CAPS = { stt: "Speech-to-text", llm: "Meeting notes" };
let settings = null;

const jsonPost = (path, body, method = "POST") =>
  api(path, { method, headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });

async function loadSettings() {
  settings = await api("/api/settings");
  return settings;
}

const provider = (vendor) => settings.providers.find((p) => p.vendor === vendor);
const label = (vendor) => provider(vendor)?.label || vendor;

function keyLine(p) {
  const k = p.key;
  if (p.vendor === "local_cli") return k.configured ? `Found: ${k.detail}` : "Neither claude nor codex was found";
  if (!p.needs_key) return "No key needed";
  if (!k.configured) return "No key yet";
  if (k.source === "saved") return `Key saved ${k.masked}`;
  if (k.source === "detected") return `Found in ${k.path} ${k.masked}`;
  return `From the environment ${k.masked}`;
}

function testLine(result) {
  if (!result) return null;
  return el("span", { class: result.ok ? "pill ok" : "pill bad" },
    `${result.ok ? "Test passed" : "Test failed"} · ${result.message}`);
}

function statusPill(p) {
  if (p.unavailable) return el("span", { class: "pill" }, "Not available");
  const tests = Object.values(p.tests || {});
  if (tests.some((t) => !t.ok)) return el("span", { class: "pill bad" }, "Test failed");
  if (tests.some((t) => t.ok)) return el("span", { class: "pill ok" }, "Test passed");
  if (p.key.configured) return el("span", { class: "pill" }, p.needs_key ? "Key set" : "Ready");
  return el("span", { class: "pill warn" }, p.needs_key ? "Key missing" : "Not found");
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
  const refresh = el("button", { type: "button", class: "btn ghost model-refresh", title: `Fetch ${label(vendor)}'s model list again, live` }, "Refresh");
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
  const test = el("button", { type: "button", class: "btn primary" }, "Test");
  test.addEventListener("click", async () => {
    test.disabled = true;
    result.replaceChildren(el("span", { class: "pill" }, "Testing with a real tiny request…"));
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
        result.replaceChildren(el("span", { class: "pill" }, "Key saved (not tested yet)"));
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
          ? `Removed from secrets.json, but a key is still found ${k.path ? `in ${k.path}` : "in the environment"}. Remove it there to stop using it.`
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
const CLIENT_LABEL = { google: "Google", microsoft: "Microsoft" };
const CLIENT_SOURCE = { environment: "from the environment", saved: "saved", built_in: "built into this app" };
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
      done(data, `Saved. Connect ${name} now works.`);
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
    const field = el("span");
    const status = el("span", { class: "muted", role: "status" });
    const persist = async () => {
      try {
        settings = await jsonPost("/api/settings", { [cap]: { vendor: select.value, model } });
        status.textContent = `Saved. The next recording uses ${label(select.value)} (${settings[cap].model}).`;
        renderProviders();
        renderSummary();
      } catch (err) {
        status.textContent = err.message;
      }
    };
    // Picking a model saves it at once; a new provider is saved with Save (or by picking).
    const drawModel = () => field.replaceChildren(modelPicker(select.value, cap, model, (v) => {
      model = v;
      persist();
    }));
    select.addEventListener("change", () => {
      model = select.value === saved().vendor ? saved().model : provider(select.value).models[cap];
      drawModel();
    });
    drawModel();
    const save = el("button", { type: "button", class: "btn primary" }, "Save");
    save.addEventListener("click", persist);
    return el("div", { class: "default-row" }, el("strong", {}, CAPS[cap]), select, field, save, status);
  }), hostNameRow(), autoDetectRow());
}

// Record a meeting without a press when one starts; stop when it ends.
function autoDetectRow() {
  const box = el("input", { type: "checkbox", id: "auto-detect", checked: !!settings.auto_detect_meetings });
  const status = el("span", { class: "muted", role: "status" });
  box.addEventListener("change", async () => {
    try {
      settings = await jsonPost("/api/settings", { auto_detect_meetings: box.checked });
      status.textContent = settings.auto_detect_meetings
        ? "On. A Zoom, Teams, Meet or Webex call that starts is recorded, and stops when it ends."
        : "Off. Press Start Recording yourself.";
    } catch (err) {
      box.checked = !box.checked;
      status.textContent = err.message;
    }
  });
  return el("div", { class: "default-row" }, el("strong", {}, "Record meetings automatically"),
    el("label", { class: "check" }, box, " When a call starts"), el("span"), el("span"), status);
}

// What notes call the person recording (Channel 0). Empty: "the host".
function hostNameRow() {
  const input = el("input", { class: "input", type: "text", maxlength: "80", value: settings.host_name || "",
    placeholder: "Your first name", "aria-label": "Your name in meeting notes" });
  const status = el("span", { class: "muted", role: "status" });
  const save = el("button", { type: "button", class: "btn primary", onclick: async () => {
    try {
      settings = await jsonPost("/api/settings", { host_name: input.value });
      status.textContent = settings.host_name ? `Saved. Notes call you ${settings.host_name}.` : "Saved. Notes call you the host.";
    } catch (err) {
      status.textContent = err.message;
    }
  } }, "Save");
  // Same columns as the provider rows above: label, field, (no model), Save, status.
  return el("div", { class: "default-row" }, el("strong", {}, "Your name in notes"), input, el("span"), save, status);
}

function renderProviders() {
  $("providers-list").replaceChildren(...settings.providers.map((p) => {
    const caps = Object.keys(CAPS).filter((c) => p.models[c]);
    const pill = el("span", {}, statusPill(p));
    const changed = () => {
      pill.replaceChildren(statusPill(provider(p.vendor)));
      renderSummary();
    };
    const card = el("article", { class: "provider" },
      el("div", { class: "provider-head" },
        el("h3", {}, p.label), pill,
        el("span", { class: "tags" }, ...caps.map((c) => el("span", { class: "tag" },
          CAPS[c], settings[c].vendor === p.vendor ? " · default" : "")))));
    if (p.unavailable) {
      card.append(el("p", { class: "muted" }, p.unavailable));
      return card;
    }
    caps.forEach((cap, i) => {
      const isDefault = settings[cap].vendor === p.vendor;
      const picker = modelPicker(p.vendor, cap, isDefault ? settings[cap].model : p.models[cap]);
      const getModel = () => picker.model();
      const status = el("span", { class: "muted", role: "status" });
      const use = el("button", { type: "button", class: "btn", title: `Use this provider and model for ${CAPS[cap]}` }, "Use as default");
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
      card.append(el("p", { class: "cap-label" }, `${CAPS[cap]} model`), picker,
        el("div", { class: "controls" }, use, status));
      // One key box per provider manages the key; extra capabilities only get their own Test.
      card.append(keyBox(p, cap, { getModel, manage: i === 0, testOnly: i > 0, onChange: () => {
        changed();
        fetchModelList(p.vendor, true); // a new key: fetch its list
      } }));
    });
    return card;
  }));
}

function renderSummary() {
  if (!settings) return;
  const s = settings;
  $("providers-summary").textContent =
    `Speech: ${label(s.stt.vendor)} (${s.stt.model}) · Notes: ${label(s.llm.vendor)} (${s.llm.model})`;
  renderReadiness(s.readiness);
}

// What a recording made now still lacks, and what happens to it meanwhile.
function renderReadiness(r) {
  const panel = $("readiness-panel");
  panel.hidden = !r || r.ready || android;
  if (panel.hidden) return;
  $("readiness-missing").replaceChildren(...r.missing.map((m) => el("li", {}, m)));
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
  status.textContent = "Fetching every provider's live model list…";
  const answers = await refreshAllLists();
  const line = (l) => `${label(l.vendor)}: ${l.source === "live" ? `${l.models.length} live` : l.source === "cache" ? `cached (${l.error || "not live"})` : l.source === "documented" ? `${l.models.length} from docs` : l.source === "fixed" ? "fixed" : l.error}`;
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
  const row = el("div", { class: "field" }, el("span", { class: "field-label" }, "Model"), model);
  const box = keyBox(p, cap, { getModel: () => wizard[cap].model, onChange: () => fetchModelList(pick.vendor, true) });
  wizard.boxes[cap] = box;
  body.append(row, box);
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
    el("p", { class: "muted" }, "Connect your calendars and Drives: as many Google and Microsoft accounts as you use. You can skip this and connect later from the Recorder page."),
    settings?.readiness?.google_sign_in_app === false
      ? el("p", { class: "pill warn" }, "This copy of VXScribe was built without a Google sign-in app, so Connect Google cannot start yet. Add one in Settings › Sign-in apps (a Client ID and Client secret), then connect.")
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
    "aria-label": "Work email domains", placeholder: "example.com",
    oninput: (e) => (wizard.domains = e.target.value) });
  return el("div", {},
    el("p", { class: "muted" }, "Where should meetings go when nothing else decides? Meetings with people from your work domains always go to Work."),
    el("div", { class: "choices" },
      opt("work", "Work Drive", "Default for meetings with no calendar match."),
      opt("personal", "Personal Drive", "Default for meetings with no calendar match.")),
    el("div", { class: "field" }, el("span", { class: "field-label" }, "Work email domains (comma-separated)"), domains));
}

async function finishStep() {
  const route = wizard.profile === "personal" ? "Personal Drive" : "Work Drive";
  await loadSettings(); // keys and accounts saved in the earlier steps
  const r = settings.readiness;
  return el("div", {},
    el("p", { class: "muted" }, "Click Finish to save. You can change any of this later in Settings."),
    el("ul", { class: "list" },
      el("li", {}, `Speech-to-text: ${label(wizard.stt.vendor)} (${wizard.stt.model})`),
      el("li", {}, `Meeting notes: ${label(wizard.llm.vendor)} (${wizard.llm.model})`),
      el("li", {}, `Meetings go to: ${route}`)),
    ...(r && !r.ready
      ? [el("p", {}, el("strong", {}, "Still missing:")),
        el("ul", { class: "list" }, ...r.missing.map((m) => el("li", {}, m))),
        el("p", { class: "pill warn" }, r.recording_now)]
      : [el("p", { class: "pill" }, r?.recording_now || "")]));
}

const STEPS = [
  ["Pick speech-to-text", () => providerStep("stt", "Turns your recordings into text. Deepgram is the default and uses your existing credits.")],
  ["Pick meeting notes", () => providerStep("llm", "Writes the summary, action items and folder name.")],
  ["Connect accounts", accountsStep],
  ["Where meetings go", routingStep],
  ["Finish", finishStep],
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

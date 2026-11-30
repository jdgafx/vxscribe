// What a model picker shows, from one /api/providers/{vendor}/models answer. Pure (no DOM), so
// extension/test/model-options.test.js runs this exact file. Loaded before settings.js.

const MODEL_CAP_LABEL = { stt: "speech-to-text", llm: "notes", tts: "voice", other: "other / unclassified" };
const MODEL_GROUP_LABEL = {
  stt: "Speech-to-text models",
  llm: "Meeting-notes (LLM) models",
  tts: "Voice (text-to-speech) models",
  other: "Other / unclassified models",
};
const MODEL_CAP_ORDER = ["stt", "llm", "tts", "other"];

// A–Z by family (the id up to its first digit: "gemini-", "openai/gpt-"), newest version first
// within a family ("gemini-3-pro" before "gemini-2.5-flash").
const modelFamily = (id) => id.toLowerCase().split(/\d/)[0];
const byNewestId = (a, b) =>
  modelFamily(a.model_id).localeCompare(modelFamily(b.model_id)) ||
  b.model_id.localeCompare(a.model_id, undefined, { numeric: true });

// One line on where the list came from: live (and when), cached (and when), docs, or the error.
function modelListStatus(list, fmt) {
  if (!list) return "Loading the live model list…";
  const count = `${list.models.length} model${list.models.length === 1 ? "" : "s"}`;
  const other = list.unclassified ? `, ${list.unclassified} unclassified` : "";
  const when = list.fetched_at ? fmt(list.fetched_at) : "";
  switch (list.source) {
    case "live":
      return `Live from ${list.endpoint} · ${count}${other} · fetched ${when}`;
    case "cache":
      return `Cached list from ${when} (not live) · ${count}${other}${list.error ? ` · Live fetch failed: ${list.error}` : ""}`;
    case "documented":
      return `${list.note}${list.error ? ` · ${list.error}` : ""}`;
    case "fixed":
      return list.note || "Fixed choices";
    default:
      return list.error || "No models.";
  }
}

// `cap` ("stt" | "llm") is what this picker chooses; models for it come first, every other model
// the provider lists follows under its own label (nothing hidden). The saved model is always an
// option, even when the list does not have it. Returns { status, notices, groups }: notices are
// disabled lines at the top (error / cached / not-live), so the box is never empty.
function modelOptions(list, cap, saved, fmt = (iso) => new Date(iso).toLocaleString()) {
  const status = modelListStatus(list, fmt);
  const notices = [];
  if (!list) notices.push("Loading the live model list…");
  else if (list.source === "cache") notices.push(`Cached list from ${list.fetched_at ? fmt(list.fetched_at) : "earlier"} (not live)`);
  else if (list.source === "documented") notices.push("Not live: no API lists this provider's speech-to-text models (copied from its docs)");
  if (list?.error) notices.push(`⚠ ${list.error}`);
  const models = list?.models || [];
  const order = [cap, ...MODEL_CAP_ORDER.filter((c) => c !== cap)];
  const groups = order.map((c) => ({ cap: c, label: MODEL_GROUP_LABEL[c], options: [] }));
  for (const m of models) {
    const caps = m.capabilities?.length ? m.capabilities : ["other"];
    const home = order.find((c) => caps.includes(c)) || "other";
    const name = m.display_name && m.display_name !== m.model_id ? ` · ${m.display_name}` : "";
    const newest = m.recommended_for?.includes(cap) ? " · newest" : "";
    groups.find((g) => g.cap === home).options.push({
      value: m.model_id,
      label: `${m.model_id}${name} [${caps.map((c) => MODEL_CAP_LABEL[c] || c).join(", ")}]${newest}`,
      selected: m.model_id === saved,
      model_id: m.model_id,
    });
  }
  for (const g of groups) g.options.sort(byNewestId);
  const out = groups.filter((g) => g.options.length);
  if (saved && !models.some((m) => m.model_id === saved)) {
    out.unshift({ cap: "saved", label: "Saved setting", options: [{ value: saved, label: `${saved} (saved; not in this list)`, selected: true, model_id: saved }] });
  }
  for (const g of out) for (const o of g.options) delete o.model_id;
  return { status, notices, groups: out };
}

// What a model picker shows, from one /api/providers/{vendor}/models answer. Pure (no DOM), so
// extension/test/model-options.test.js runs this exact file. Loaded before settings.js.

const MODEL_GROUP_LABEL = {
  stt: "Speech-to-text models",
  llm: "Meeting-notes models",
  tts: "Voice models",
  other: "Other models",
};
const MODEL_CAP_ORDER = ["stt", "llm", "tts", "other"];

// A–Z by family (the id up to its first digit: "gemini-", "openai/gpt-"), newest version first
// within a family ("gemini-3-pro" before "gemini-2.5-flash").
const modelFamily = (id) => id.toLowerCase().split(/\d/)[0];
const byNewestId = (a, b) =>
  modelFamily(a.model_id).localeCompare(modelFamily(b.model_id)) ||
  b.model_id.localeCompare(a.model_id, undefined, { numeric: true });

// One plain line on the list: how many models and when it was checked, or why it could not be.
function modelListStatus(list, fmt) {
  if (!list) return "Loading models…";
  const count = `${list.models.length} model${list.models.length === 1 ? "" : "s"}`;
  const when = list.fetched_at ? fmt(list.fetched_at) : "";
  switch (list.source) {
    case "live":
      return `${count} · up to date (checked ${when})`;
    case "cache":
      return `${count} · last checked ${when || "earlier"}; couldn't check again just now${list.error ? ` (${list.error})` : ""}`;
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
  if (!list) notices.push("Loading models…");
  else if (list.source === "cache") notices.push(`List from ${list.fetched_at ? fmt(list.fetched_at) : "earlier"}`);
  else if (list.source === "documented") notices.push("This provider doesn't publish a live list; these come from its website");
  if (list?.error) notices.push(`⚠ ${list.error}`);
  const models = list?.models || [];
  const order = [cap, ...MODEL_CAP_ORDER.filter((c) => c !== cap)];
  const groups = order.map((c) => ({ cap: c, label: MODEL_GROUP_LABEL[c], options: [] }));
  // A model reads by its own name; the id is added only where two models share a name.
  const named = (m) => m.display_name || m.model_id;
  const seen = {};
  for (const m of models) seen[named(m)] = (seen[named(m)] || 0) + 1;
  for (const m of models) {
    const caps = m.capabilities?.length ? m.capabilities : ["other"];
    const home = order.find((c) => caps.includes(c)) || "other";
    const id = named(m) !== m.model_id && seen[named(m)] > 1 ? ` (${m.model_id})` : "";
    const newest = m.recommended_for?.includes(cap) ? " · recommended" : "";
    groups.find((g) => g.cap === home).options.push({
      value: m.model_id,
      label: `${named(m)}${id}${newest}`,
      selected: m.model_id === saved,
      model_id: m.model_id,
    });
  }
  for (const g of groups) g.options.sort(byNewestId);
  const out = groups.filter((g) => g.options.length);
  if (saved && !models.some((m) => m.model_id === saved)) {
    out.unshift({ cap: "saved", label: "Your current choice", options: [{ value: saved, label: `${saved} (current choice)`, selected: true, model_id: saved }] });
  }
  for (const g of out) for (const o of g.options) delete o.model_id;
  return { status, notices, groups: out };
}

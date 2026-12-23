"use strict";

// ---- helpers ---------------------------------------------------------------------------------

const $ = (id) => document.getElementById(id);

/** Make an element. Text is always text, never markup. */
function h(tag, attrs, ...kids) {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v == null || v === false) continue;
    if (k.startsWith("on")) n.addEventListener(k.slice(2), v);
    else if (k === "value" || k === "checked") n[k] = v;
    else n.setAttribute(k === "cls" ? "class" : k, v === true ? "" : v);
  }
  n.append(...kids.flat(9).filter((k) => k != null && k !== false));
  return n;
}

/** The organisation being looked after, or "" for the box's owner's own. */
let org = sessionStorage.getItem("org") || "";
// What is about the box, whichever organisation is being looked after.
const BOX = /^\/(backups|blocked-addresses|certificates|organisations|settings)\b/;

async function api(method, path, body, type) {
  // The console's own addresses take the login the browser already has; the API takes our session.
  const console_ = path.startsWith("/_") || path === "/info";
  const as = BOX.test(path) ? "" : org;
  const headers = console_ ? {} : { Authorization: "Bearer " + (as && TOKEN.startsWith("tenant:") ? "tenant:" + as : TOKEN) };
  if (as && !console_) headers["X-Commos-Tenant"] = as;
  if (body !== undefined) headers["Content-Type"] = type || "application/json";
  const r = await fetch(console_ ? path : "/v1" + path, {
    method, headers, body: body === undefined ? undefined : type ? body : JSON.stringify(body),
  });
  if (r.status === 401 && !console_ && TOKEN.startsWith("admin:")) { location.reload(); throw new Error("Signing in again…"); }
  if (!r.ok) {
    const p = await r.json().catch(() => ({}));
    throw new Error(p.detail || p.title || "The server said " + r.status);
  }
  if (r.status === 204) return null;
  return (r.headers.get("content-type") || "").includes("json") ? r.json() : r.blob();
}

/** Every item of a list, across pages. */
async function all(path) {
  let items = [], cursor = null;
  do {
    const p = await api("GET", path + "?limit=200" + (cursor ? "&cursor=" + encodeURIComponent(cursor) : ""));
    items = items.concat(p.items || []);
    cursor = p.next_cursor;
  } while (cursor && items.length < 2000);
  return items;
}

/** What has been fetched, by name. Sections say which they need. */
const D = {};
const SOURCES = {
  extensions: "/extensions", routes: "/routes", devices: "/devices", groups: "/ring-groups", queues: "/queues",
  menus: "/ivrs", forwardings: "/forwardings", carriers: "/carriers", gateways: "/gateways", lineStatus: "/gateway-status", trunks: "/trunks",
  dids: "/dids", registrations: "/registrations", flows: "/call-flows", flowStatus: "/call-flow-status", policies: "/policies", parked: "/parked-calls", rooms: "/conferences",
  users: "/users", automations: "/automations", organisations: "/organisations",
};
async function need(...names) {
  await Promise.all(names.map(async (n) => {
    D[n] = SOURCES[n] ? await all(SOURCES[n]) : (await api("GET", { calls: "/calls", voicemails: "/voicemails", recordings: "/recordings" }[n] + "?limit=100&cursor=newest")).items;
    // Setup used to keep a phone's hardware address in place of a name.
    if (n === "rooms") D[n] = D[n].filter((r) => r.state !== "ENDED");
    if (n === "extensions") D[n].forEach((e) => { if (/^[0-9a-f]{12}$/.test(e.label)) e.label = ""; });
  }));
}

let toastTimer;
function toast(msg, bad) {
  const t = $("toast");
  t.textContent = msg;
  t.className = "toast show" + (bad ? " bad" : "");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (t.className = "toast"), bad ? 7000 : 3000);
}

/** A button that does something, shows if it failed, and refreshes the page. */
function button(label, act, cls) {
  const b = h("button", { type: "button", cls, onclick: async () => {
    b.disabled = true;
    try { const said = await act(); if (said) toast(said); if (said !== false) await show(); }
    catch (e) { toast(e.message, true); }
    b.disabled = false;
  } }, label);
  return b;
}
/** Give the browser a file to keep. */
function keep(blob, name) {
  const url = URL.createObjectURL(blob);
  h("a", { href: url, download: name }).click();
  setTimeout(() => URL.revokeObjectURL(url), 60000);
}
const size = (n) => n < 1e6 ? Math.max(1, Math.round(n / 1e3)) + " KB" : n < 1e9 ? (n / 1e6).toFixed(1) + " MB" : (n / 1e9).toFixed(1) + " GB";
/** A button that only opens something. */
const opens = (label, act, cls) => h("button", { type: "button", cls, onclick: () => Promise.resolve(act()).catch((e) => toast(e.message, true)) }, label);
const removes = (what, act) => button("Delete", async () => {
  if (!confirm("Delete " + what + "?")) return false;
  await act();
  return "Deleted";
}, "danger");

const badge = (text, colour) => h("span", { cls: "badge" }, h("span", { cls: "lamp " + colour }), text);

const time = (v) => {
  const d = new Date(v), today = new Date().toDateString() === d.toDateString();
  return d.toLocaleString([], today ? { hour: "2-digit", minute: "2-digit" } : { day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" });
};
const byName = (a, b) => a.display_name.localeCompare(b.display_name);
const duration = (ms) => { const s = Math.max(0, Math.round(ms / 1000)); return Math.floor(s / 60) + ":" + String(s % 60).padStart(2, "0"); };

function card(title, hint, acts, ...body) {
  return h("section", { cls: "card" },
    h("div", { cls: "head" }, h("div", null, h("h2", null, title), hint && h("p", { cls: "hint" }, hint)), h("div", { cls: "acts" }, acts)), body);
}
function row({ num, title, sub, badges, acts }) {
  return h("div", { cls: "row" }, num != null && h("div", { cls: "num" }, num),
    h("div", { cls: "main" }, h("div", { cls: "t" }, title), sub && h("div", { cls: "s" }, sub)), badges, h("div", { cls: "acts" }, acts));
}
const list = (items, one, none) => items.length ? h("div", { cls: "scroll" }, items.map(one)) : h("div", { cls: "empty" }, none);

/** A form in a dialog. `fields` are elements made by `field`; `save` gets nothing and reads them. */
function form(title, hint, fields, save, saveLabel) {
  const dlg = $("dlg"), problem = h("div", { cls: "problem", role: "alert" });
  const ok = h("button", { type: "submit", cls: "primary" }, saveLabel || "Save");
  dlg.replaceChildren(h("form", { onsubmit: async (ev) => {
    ev.preventDefault();
    ok.disabled = true; problem.textContent = "";
    try { const said = await save(); dlg.close(); toast(typeof said === "string" ? said : "Saved"); await show(); }
    catch (e) { problem.textContent = e.message; }
    ok.disabled = false;
  } }, h("h3", null, title), hint && h("p", { cls: "hint" }, hint), fields, problem,
    h("div", { cls: "formacts" }, h("button", { type: "button", onclick: () => dlg.close() }, save ? "Cancel" : "Close"), save && ok)));
  dlg.showModal();
}
let fieldId = 0;
function field(label, input, help) {
  const id = "f" + ++fieldId;
  (input.matches("input,select,textarea") ? input : input.querySelector("input,select,textarea") || input).id = id;
  return h("div", { cls: "field" }, h("label", { for: id }, label), input, help && h("div", { cls: "help" }, help));
}
const text = (value, attrs) => h("input", { value: value == null ? "" : value, ...attrs });
const choice = (value, options) => {
  const s = h("select", null, options.map(([v, t]) => h("option", { value: v }, t)));
  s.value = value == null ? options[0][0] : value;
  return s;
};
const tick = (label, on) => { const i = h("input", { type: "checkbox", checked: !!on }); const l = h("label", { cls: "check" }, i, label); l.box = i; return l; };

// ---- where calls go --------------------------------------------------------------------------

const PLACES = ["extensions", "groups", "queues", "menus", "flows", "rooms"];
const named = (x, what) => x.label || x.name || what + " " + x.id.slice(-4);
/** Who is at a phone: whoever is checked in, or the name it has. */
const whoAt = (e, when) => (e && ((e.occupant && !(when < e.occupant.since) && e.occupant.name) || e.label)) || "";
/** With `when`, who it was then: a guest did not make the calls of whoever had the room before. */
const extName = (n, when) => { const e = (D.extensions || []).find((x) => x.number === n), who = whoAt(e, when); return who ? who + " (" + n + ")" : n; };
const user = (ref) => String(ref || "").replace(/^[a-z]+:/i, "").replace(/^\+?([^@]*)@.*$/, (m) => m.split("@")[0]);

/** A `destination_ref` in words. */
function where(ref, when) {
  if (!ref) return "nowhere";
  const [kind, rest] = ref.includes(":") ? [ref.slice(0, ref.indexOf(":")).toLowerCase(), ref.slice(ref.indexOf(":") + 1)] : ["sip", ref];
  const find = (l, what) => { const x = (D[l] || []).find((y) => y.id === rest); return x ? what + " “" + named(x, what) + "”" : "a deleted " + what.toLowerCase(); };
  switch (kind) {
    case "ringgroup": return find("groups", "Group");
    case "queue": return find("queues", "Queue");
    case "ivr": return find("menus", "Menu");
    case "callflow": return find("flows", "Opening hours");
    case "conference": return find("rooms", "Conference");
    case "voicemail": return rest ? "Voicemail of " + extName(user(rest), when) : "Voicemail";
    case "external": case "tel": return "Outside number " + rest;
    case "hangup": return "Hang up";
    default: return extName(user(ref), when);
  }
}

/** Choose where a call goes. `.ref()` is the `destination_ref`, or "" for none. */
function destination(value, { none, only } = {}) {
  const groups = [
    ["People", D.extensions.map((e) => ["sip:" + e.number, extName(e.number)])],
    ["Groups", D.groups.map((g) => ["ringgroup:" + g.id, named(g, "Group")])],
    ["Queues", D.queues.map((q) => ["queue:" + q.id, named(q, "Queue")])],
    ["Menus", D.menus.map((m) => ["ivr:" + m.id, named(m, "Menu")])],
    ["Opening hours", D.flows.map((f) => ["callflow:" + f.id, named(f, "Opening hours")])],
    ["Conferences", D.rooms.map((r) => ["conference:" + r.id, named(r, "Conference")])],
    ["Voicemail", D.extensions.map((e) => ["voicemail:" + e.number, "Voicemail of " + extName(e.number)])],
  ].filter(([g, o]) => o.length && (!only || only.includes(g)));
  const outside = text("", { type: "tel", placeholder: "+1 415 555 0100", "aria-label": "Outside number" });
  const sel = h("select", { onchange: () => (outside.hidden = sel.value !== "external:") },
    h("option", { value: "" }, none || "Choose…"),
    groups.map(([g, o]) => h("optgroup", { label: g }, o.map(([v, t]) => h("option", { value: v }, t)))),
    h("optgroup", { label: "Other" }, h("option", { value: "external:" }, "An outside number…"), !only && h("option", { value: "hangup" }, "Hang up")));
  const v = value || "";
  const same = groups.flatMap(([, o]) => o).find(([r]) => r === v || (r.startsWith("sip:") && r === "sip:" + user(v) && !/^(external|voicemail|ringgroup|queue|ivr|callflow|conference|tel):/.test(v)));
  if (/^(external|tel):/.test(v)) { sel.value = "external:"; outside.value = v.replace(/^\w+:/, ""); }
  else if (same) sel.value = same[0];
  else if (v === "hangup") sel.value = v;
  else if (v) { sel.append(h("option", { value: v }, where(v))); sel.value = v; }
  outside.hidden = sel.value !== "external:";
  const box = h("div", null, sel, outside);
  outside.style.marginTop = "8px";
  box.ref = () => sel.value === "external:" ? (outside.value.trim() ? "external:" + outside.value.replace(/[^\d+]/g, "") : "") : sel.value;
  return box;
}
function chosen(box, what) {
  const r = box.ref();
  if (!r) throw new Error("Choose " + what + ".");
  return r;
}

/** An editable, ordered list of destinations. */
function destinations(values, only) {
  const box = h("div");
  const add = (v) => {
    const d = destination(v, { only });
    const line = h("div", { cls: "line" }, d, h("button", { type: "button", "aria-label": "Remove", onclick: () => line.remove() }, "✕"));
    d.style.flex = "1"; line.ref = d.ref;
    box.insertBefore(line, more);
  };
  const more = h("button", { type: "button", onclick: () => add("") }, "+ Add");
  box.append(more);
  (values && values.length ? values : [""]).forEach(add);
  box.refs = () => [...box.querySelectorAll(".line")].map((l) => l.ref()).filter(Boolean);
  return box;
}

// ---- Now -------------------------------------------------------------------------------------

const LIVE = { INITIATED: ["Connecting", "info"], RINGING: ["Ringing", "warn"], ANSWERED: ["Talking", "ok"], HELD: ["On hold", "purple"] };
const DONE = { ENDED: ["Ended", "grey"], NO_ANSWER: ["No answer", "warn"], BUSY: ["Busy", "warn"], REJECTED: ["Refused", "err"], FAILED: ["Failed", "err"] };
const WHY = {
  NO_TRUNK: "no outside line is set up or working", POLICY: "not allowed by the calling rules", UNALLOCATED_NUMBER: "nobody has that number",
  TRUNK_UNAVAILABLE: "the phone company did not respond", REFUSED_BY_CARRIER: "the phone company refused it", CALLER_OFFLINE: "that phone is not connected",
  CALLER_DECLINED: "declined at the phone", NO_COMMON_CODEC: "the phones have no audio format in common", LOOP: "forwarding goes round in circles", NOBODY_CALLED: "nobody had called that phone", FEATURE_REFUSED: "the phone code could not be carried out", INVALID_NUMBER: "not a valid number",
  NOTHING_PARKED: "no call was parked there", NOTHING_RINGING: "no call was ringing to pick up", NO_SUCH_CONFERENCE: "that conference no longer exists", WRONG_PIN: "the conference PIN was wrong", NO_SUCH_GROUP: "there is no such group", PARKING_FULL: "every parking place was taken",
};

function placeCall(from, to) {
  const a = choice(from || myPhone(), D.extensions.filter(ownPhone).map((e) => [e.number, extName(e.number)]));
  const b = destination(to || "");
  form("Place a call", "The first phone rings. When it is picked up, it calls the second.",
    [field("Ring this phone", a), field("Then call", b)], async () => {
      const to = chosen(b, "who to call");
      localStorage.setItem("my-phone", a.value);
      await api("POST", "/calls", { direction: to.startsWith("external:") ? "OUTBOUND" : "INTERNAL", from_ref: "sip:" + a.value, to_ref: to });
      return "Ringing " + extName(a.value);
    }, "Call");
}

function transferCall(c) {
  const to = destination(""), who = choice(c.to_ref, [[c.from_ref, where(c.from_ref) + " lets go"], [c.to_ref, where(c.to_ref) + " lets go"]]);
  form("Transfer this call", null, [field("Send the call to", to), field("Who is done with the call?", who)], async () => {
    await api("POST", `/calls/${c.id}/transfer`, { to_ref: chosen(to, "where to send the call"), from_ref: who.value });
    return "Transferred";
  }, "Transfer");
}

// Whoever is ours lets go of a call that is parked; if both are, it is the one who was called.
const park = (c) => api("POST", `/calls/${c.id}/transfer`, { to_ref: "park", from_ref: c.direction === "OUTBOUND" ? c.from_ref : c.to_ref }).then(() => "Parked");

const callTitle = (c) => where(c.from_ref, c.created_at) + " → " + where(c.to_ref, c.created_at);

function inviteTo(r) {
  const who = destination("", { only: ["People"] });
  form("Add somebody to " + named(r, "Conference"), "Their phone rings, and they join when they answer.", [field("Call", who)], async () => {
    await api("POST", `/conferences/${r.id}/invite`, { to_ref: chosen(who, "whom to call") });
    return "Calling them";
  }, "Call");
}

function roomNow(r, people) {
  const name = "“" + named(r, "Conference") + "”";
  return card("Conference " + name, people.length === 1 ? "1 person" : people.length + " people", [
    opens("Add somebody", () => inviteTo(r)),
  ], list(people, (p) => row({
    title: p.internal === false ? p.number : extName(p.number), sub: "Here " + duration(Date.now() - new Date(p.since)),
    badges: p.muted ? badge("Muted", "grey") : p.talking && badge("Speaking", "ok"),
    acts: [
      button(p.muted ? "Unmute" : "Mute", () => api("POST", `/conferences/${r.id}/mute`, { call_id: p.call_id, muted: !p.muted }).then(() => (p.muted ? "Can be heard again" : "Muted"))),
      button("Remove", () => api("POST", `/calls/${p.call_id}/hangup`, {}).then(() => "Removed"), "danger"),
    ],
  }), ""));
}

/** Every call in a period, as a file for a spreadsheet. */
function downloadCalls() {
  const day = (d) => new Date(d.getTime() - d.getTimezoneOffset() * 60000).toISOString().slice(0, 10), now = new Date();
  const from = text(day(new Date(now.getFullYear(), now.getMonth(), 1)), { type: "date", required: true }), to = text(day(now), { type: "date", required: true });
  const who = choice("", [["", "Everybody"], ...D.extensions.map((e) => [e.number, extName(e.number)])]);
  form("Download calls", "A list with who called whom, for how long and what it cost, to open in Excel or another spreadsheet.", [field("From", from), field("Up to and including", to), field("Calls of", who)], async () => {
    const start = new Date(from.value + "T00:00"), end = new Date(to.value + "T00:00");
    end.setDate(end.getDate() + 1);
    if (!(start < end)) throw new Error("The first day must come before the last.");
    const made = await api("POST", "/billing/exports", { from: start.toISOString(), to: end.toISOString(), ...(who.value && { extension: who.value }) });
    keep(await api("GET", `/objects/${made.object_id}/content`), `calls ${from.value} to ${to.value}.csv`);
    return "Downloaded";
  }, "Download");
}

__NOW__
// ---- People & phones -------------------------------------------------------------------------

const routeOf = (e) => ((D.routes || []).find((r) => r.id === e.route_id) || {}).destination_ref || "sip:" + e.number;
const FORWARD = [["OFF", "Off"], ["ALWAYS", "Always"], ["BUSY", "When busy"], ["NO_ANSWER", "When not answered"], ["UNAVAILABLE", "When the phone is off"]];

/** The numbers a phone's keys watch. */
function watchList(e) {
  const own = D.extensions.filter((x) => !e || x.number !== e.number).map((x) => [x.number, extName(x.number)]);
  const places = [1, 2, 3, 4, 5, 6, 7, 8, 9].map((n) => ["*70" + n, "Parking place " + n]);
  const box = h("div");
  const add = (v) => {
    const known = [...own, ...places], sel = choice(v, [["", "Choose…"], ...known, ...(v && !known.some(([n]) => n === v) ? [[v, v]] : [])]);
    sel.style.flex = "1";
    const line = h("div", { cls: "line" }, sel, h("button", { type: "button", "aria-label": "Remove", onclick: () => line.remove() }, "✕"));
    box.insertBefore(line, more);
  };
  const more = h("button", { type: "button", onclick: () => add("") }, "+ Add a key");
  box.append(more);
  ((e && e.watches) || []).forEach(add);
  box.numbers = () => [...box.querySelectorAll("select")].map((s) => s.value).filter(Boolean);
  return box;
}

/** The phones somebody can be at. */
const seats = (some) => [["", "Choose…"], ...D.extensions.filter((e) => ownPhone(e) && some(e)).sort((a, b) => a.number.localeCompare(b.number, undefined, { numeric: true })).map((e) => [e.number, extName(e.number)])];
const SCREEN = { UPDATING: "The phone is being told", UPDATED: "The phone shows it", ON_A_CALL: "The phone shows it when its call is over", OFFLINE: "The phone shows it once it is connected", NO_ANSWER: "The phone has not reacted: restart it by hand" };
/** Say when the phone shows what it should, which takes some seconds, or a minute if it has to restart. */
async function watchScreen(number) {
  for (let i = 0; i < 60; i++) {
    await new Promise((r) => setTimeout(r, 3000));
    const p = await api("GET", `/extensions/${encodeURIComponent(number)}/phone`).catch(() => null);
    if (!p || p.progress === "UPDATING") continue;
    return toast(extName(number) + ": " + (SCREEN[p.progress] || "done").replace(/^T/, "t") + ".", p.progress === "NO_ANSWER");
  }
}

/** Somebody is at a phone from now on: a guest in a room, a colleague at a shared desk. */
function checkIn(e) {
  const there = e && e.occupant;
  const place = e ? null : choice("", seats((x) => !x.occupant));
  const name = text(there && there.name, { required: true, maxlength: 64, autocomplete: "off" });
  // What the screen says follows the name in the way it did last time, until it is changed by hand.
  const way = localStorage.getItem("screen") || "{name}";
  const screen = text(there && (there.display || there.name), { maxlength: 64, autocomplete: "off" });
  let own = !!there && there.display !== undefined;
  const listed = tick("Show this name in the phonebook on other phones", there ? there.listed : localStorage.getItem("screen-listed") === "1");
  name.oninput = () => { if (!own) screen.value = name.value && way.replace("{name}", name.value); };
  screen.oninput = () => (own = screen.value !== "");
  form(there ? "Change who is at " + e.number : "Check in" + (e ? " at " + (e.label || e.number) : ""), null, [
    place && field("Room or desk", place),
    field("Name", name, "Other phones show it when this one calls."),
    field("The phone's own screen says", screen, "Such as “Welcome, Ms Rao”. The next one will be made in the same way."),
    listed,
  ], async () => {
    const number = e ? e.number : place.value, said = screen.value.trim(), who = name.value.trim();
    if (!number) throw new Error("Choose a room or desk.");
    if (said.includes(who)) localStorage.setItem("screen", said.replace(who, "{name}"));
    localStorage.setItem("screen-listed", listed.box.checked ? "1" : "");
    const p = await api("POST", `/extensions/${encodeURIComponent(number)}/check-in`, { name: who, display: said && said !== who ? said : null, listed: listed.box.checked, replace: !!there });
    if (p.progress === "UPDATING") watchScreen(number);
    return (there ? "Changed. " : "Checked in. ") + SCREEN[p.progress] + ".";
  }, there ? "Save" : "Check in");
}

function checkOut(e) {
  const room = e ? null : choice("", seats(() => true)), restart = tick("Restart the phone, to undo changes made on it", true);
  form("Check out" + (e ? " " + extName(e.number) : ""), "Takes the name off the phone, deletes its voicemail for good and turns off forwarding and do not disturb, ready for the next person. The list of calls is kept.", [room && field("Room or desk", room), restart], async () => {
    const number = e ? e.number : room.value;
    if (!number) throw new Error("Choose a room or desk.");
    const done = await api("POST", `/extensions/${encodeURIComponent(number)}/check-out`, { restart: restart.box.checked });
    if (done.progress === "UPDATING") watchScreen(number);
    return "Checked out" + (done.voicemails ? "; voicemail messages deleted: " + done.voicemails : "") + (done.progress === "OFFLINE" ? ". The phone is not connected: it changes once it is" : "") + ".";
  }, "Check out");
}

function editExtension(e) {
  const number = text(e && e.number, { required: true, inputmode: "numeric", pattern: "[0-9]{1,12}", title: "digits only" });
  const label = text(e && e.label, { placeholder: "Front desk" });
  const own = !e || user(routeOf(e)) === e.number;
  const dest = destination(own ? "" : routeOf(e), { none: "Its own phone" });
  const limit = e && limitOf(e.number), may = choice(limit ? limitName(limit) : "", MAY_CALL), quiet = tick("Do not disturb: do not ring, act as if nobody answered", e && e.do_not_disturb);
  const hidden = tick("Leave out of the phonebook on the phones", e && e.unlisted), keys = watchList(e);
  form(e ? "Extension " + e.number : "Add an extension", null, [
    field("Number", number), field("Name", label, "Shown on other phones when it calls."),
    field("Calls to this number ring", dest, "Usually its own phone. A number can also stand for a group, queue or menu."),
    field("May call", may, "Emergency numbers always work. PINs are given out below, under “People with a PIN”."), e && quiet, e && hidden,
    e && field("Keys that show who is busy", keys, "They light up while that extension is on a call, and call it when pressed. Yealink, Grandstream and Snom phones set them up when they restart; on others, add a “BLF” key for the number on the phone."),
  ], async () => {
    const body = { number: number.value, label: label.value, destination_ref: dest.ref() || "sip:" + number.value };
    if (e) Object.assign(body, { do_not_disturb: quiet.box.checked, unlisted: hidden.box.checked, watches: keys.numbers() });
    e ? await api("PATCH", "/extensions/" + e.id, body) : await api("POST", "/extensions", body);
    await saveLimit(limit, number.value, may.value);
  });
}

// Who may call where is kept as policies; the choice for one extension is the one about just it.
const MAY_CALL = [["", "Whatever this system allows"], ["ABROAD", "Anywhere, also abroad"], ["NATIONAL", "Anywhere but abroad"], ["PIN", "Outside only after entering a PIN"], ["INSIDE", "Only inside"]];
const LIMITS = { ABROAD: ["ALLOW", ["INTERNATIONAL"]], NATIONAL: ["DENY", ["INTERNATIONAL"]], PIN: ["REQUIRE_IDENTITY", ["NATIONAL", "INTERNATIONAL"]], INSIDE: ["DENY", ["NATIONAL", "INTERNATIONAL"]] };
const limitName = (p) => { const c = p.conditions || {}; return Object.keys(c).join() === "destinations" ? (Object.entries(LIMITS).find(([, [eff, d]]) => p.effect === eff && d.join() === c.destinations.join()) || [])[0] : undefined; };
const limitOf = (n) => D.policies.find((p) => p.subject === "extension:" + n && limitName(p));
async function saveLimit(now, number, want) {
  if (!want) { if (now) await api("DELETE", "/policies/" + now.id); return; }
  const [effect, destinations] = LIMITS[want], body = { subject: "extension:" + number, effect, conditions: { destinations }, priority: 100 };
  now ? await api("PATCH", "/policies/" + now.id, body) : await api("POST", "/policies", body);
}

const forwardsOf = (e) => D.forwardings.filter((f) => f.number === e.number);
function editForwarding(e) {
  const rules = forwardsOf(e), on = rules.filter((f) => f.enabled), rule = () => rules.find((f) => f.mode === mode.value);
  const mode = choice((on.find((f) => f.mode === "ALWAYS") || on[0] || { mode: "OFF" }).mode, FORWARD);
  const to = h("div"), secs = text(20, { type: "number", min: 5, max: 120 }), rest = h("div", null, field("To", to), field("Seconds to ring each", secs));
  let targets;
  const draw = () => {
    const f = rule();
    to.replaceChildren((targets = destinations(f && f.enabled ? f.targets : [])));
    secs.value = (f && f.ring_seconds) || 20;
    rest.hidden = mode.value === "OFF";
  };
  mode.addEventListener("change", draw); draw();
  form("Forward calls for " + extName(e.number), "If there are several, they are tried in order. Being busy and not answering can go to different places: set one, save, then the other.",
    [field("Forward", mode), rest], async () => {
      const refs = targets.refs(), f = rule();
      if (mode.value === "OFF") { for (const r of rules) await api("DELETE", "/forwardings/" + r.id); return "Forwarding is off"; }
      if (!refs.length && f) { await api("DELETE", "/forwardings/" + f.id); return "Not forwarded any more"; }
      if (!refs.length) throw new Error("Choose where to forward to.");
      const body = { number: e.number, enabled: true, mode: mode.value, targets: refs, ring_seconds: Number(secs.value) };
      f ? await api("PATCH", "/forwardings/" + f.id, body) : await api("POST", "/forwardings", body);
    });
}

async function showLogin(e) {
  const c = await api("GET", `/extensions/${e.id}/sip-credential`);
  // A browser only lets a page use the microphone if it came over HTTPS.
  const at = isSecureContext ? location.origin : c.https_port && `https://${location.hostname}:${c.https_port}`;
  const link = at && `${at}/phone#${new URLSearchParams({ n: c.username, p: c.password, d: c.server.replace(/:\d+$/, ""), l: e.label || "" })}`;
  form("Connect a phone or app as " + extName(e.number), null,
    [h("h4", null, "In a web browser"),
      link ? [h("p", { cls: "hint" }, "Calls are made and answered in the page itself, on a computer or a mobile. Send the link to whoever uses this extension: it signs them in."),
        h("p", null, h("a", { cls: "button", href: link, target: "_blank", rel: "noopener" }, "Open the web phone"), " ",
          h("button", { type: "button", onclick: async (ev) => {
            const b = ev.currentTarget;
            try { await navigator.clipboard.writeText(link); b.textContent = "Copied"; } catch { prompt("Copy this link:", link); }
          } }, "Copy the link"))]
        : h("p", { cls: "hint" }, "Turn on calls from a browser first: Settings, Browsers and network."),
      h("h4", null, "On a desk phone or in an app"),
      h("p", { cls: "hint" }, "Enter these in its SIP account settings. Keep the password private: it lets anybody make calls as this extension."),
      h("div", { cls: "kv" }, [["Server", c.server], ...(c.outbound_proxy ? [["Outbound proxy", c.outbound_proxy]] : []), ["Username", c.username], ["Password", c.password]].flatMap(([k, v]) => [h("span", null, k), h("code", null, v)]))]);
}

/** People with a PIN, who can say who they are on any phone. */
function editPerson(u) {
  const name = text(u && u.display_name, { required: true }), pin = text("", { inputmode: "numeric", autocomplete: "off", pattern: "[0-9]{4,12}", title: "4 to 12 digits", required: !u, placeholder: u ? "Leave empty to keep the present one" : "" });
  form(u ? u.display_name : "Add a person", null, [field("Name", name), field("PIN", pin, "4 to 12 digits, different for everybody. It cannot be looked up later, only changed.")], async () => {
    if (u && name.value !== u.display_name) await api("PATCH", "/users/" + u.id, { display_name: name.value });
    if (u) return pin.value ? api("PUT", `/users/${u.id}/pin`, { pin: pin.value }) : null;
    const made = await api("POST", "/users", { display_name: name.value });
    try {
      await api("POST", `/users/${made.id}/activate`, {});
      await api("PUT", `/users/${made.id}/pin`, { pin: pin.value });
    } catch (e) { await api("DELETE", "/users/" + made.id); throw e; }
  });
}

/** What is seldom needed, or cannot be undone, is out of the way. */
function moreAbout(e, connected) {
  const phone = D.registrations.filter((r) => user(r.aor) === e.number).map((r) => r.user_agent || r.contact).join(", ");
  form(extName(e.number), phone || "No phone is connected.", [h("div", { cls: "more" },
    e.occupant && opens("Change the name on it", () => { $("dlg").close(); checkIn(e); }),
    connected && button("Restart the phone", async () => { await api("POST", "/onboarding/reboot-extension", { number: e.number }); $("dlg").close(); return "The phone is restarting. That takes a minute or two."; }),
    button("Delete this extension", async () => {
      if (!confirm("Delete extension " + extName(e.number) + "?")) return false;
      await api("DELETE", "/extensions/" + e.id); $("dlg").close();
      return "Deleted";
    }, "danger"))]);
}

let filter = "";
async function peopleTab() {
  await need(...PLACES, "routes", "forwardings", "registrations", "policies", "users");
  const people = D.users.filter((u) => u.state !== "DEACTIVATED").sort(byName);
  const online = new Set(D.registrations.map((r) => user(r.aor)));
  const rows = h("div");
  const draw = () => rows.replaceChildren(list(
    D.extensions.filter((e) => (e.number + " " + (e.label || "") + " " + whoAt(e)).toLowerCase().includes(filter)).sort((a, b) => a.number.localeCompare(b.number, undefined, { numeric: true })),
    (e) => {
      const fwds = forwardsOf(e).filter((f) => f.enabled && (f.targets || []).length), limit = limitOf(e.number), dest = routeOf(e), own = user(dest) === e.number;
      return row({
        num: e.number, title: whoAt(e) || "Extension " + e.number,
        sub: [e.occupant && [e.label, "checked in " + time(e.occupant.since)].filter(Boolean).join(", ").replace(/^c/, "C"), !own && "Goes to " + where(dest), fwds.map((f) => "Forwarded " + FORWARD.find(([m]) => m === f.mode)[1].toLowerCase() + " to " + f.targets.map(where).join(", then ")).join(" · "), limit && "May call " + MAY_CALL.find(([m]) => m === limitName(limit))[1].replace(/^./, (c) => c.toLowerCase())].filter(Boolean).join(" · "),
        badges: e.do_not_disturb ? badge("Do not disturb", "purple") : own && (online.has(e.number) ? badge("Ready", "ok") : badge("Offline", "grey")),
        acts: [
          opens("Edit", () => editExtension(e)), opens("Forward", () => editForwarding(e)),
          own && (e.occupant ? opens("Check out", () => checkOut(e)) : opens("Check in", () => checkIn(e))),
          own && opens("Connect", () => showLogin(e)),
          opens("More", () => moreAbout(e, online.has(e.number))),
        ],
      });
    }, filter ? "Nobody matches." : "No extensions yet."));
  draw();
  return [card("Phones", "Everybody who can be called, and the phones they use.", [
    h("input", { cls: "search", type: "search", placeholder: "Find…", "aria-label": "Find an extension", value: filter, oninput: (ev) => { filter = ev.target.value.toLowerCase(); draw(); } }),
    D.extensions.length > 0 && opens("Check in", () => checkIn()), h("a", { cls: "button", href: "#setup" }, "Find phones"), opens("Add extension", () => editExtension(), "primary"),
  ], rows),
  card("People with a PIN", "For phones that ask for one before an outside call: set that with “May call” on the extension. The downloaded list of calls then says who made each.", opens("Add person", () => editPerson()),
    list(people, (u) => row({ title: u.display_name, sub: u.email, badges: u.state === "ACTIVE" ? null : badge("Not active", "grey"), acts: [
      opens("Edit", () => editPerson(u)),
      removes(u.display_name + " and their PIN", async () => { await api("DELETE", `/users/${u.id}/pin`); await api("DELETE", "/users/" + u.id); }),
    ] }), "Nobody has a PIN yet.")),
  card("Phone codes", "What people can dial on their own phone.", null, h("div", { cls: "kv" }, CODES.flatMap(([c, t]) => [h("code", null, c), h("span", null, t)])))];
}
const CODES = [
  ["*97", "Hear your voicemail"], ["*98", "Hear voicemail from any phone"], ["*69", "Call back whoever called last"],
  ["*72", "Forward all calls: dial it, then the number"], ["*73", "Stop forwarding"],
  ["*90 / *91", "Forward when busy: on / off"], ["*92 / *93", "Forward when not answered: on / off"],
  ["*78 / *79", "Do not disturb: on / off"], ["*43", "Test the sound: hear yourself"],
  ["*8", "Answer a call ringing at a colleague in your group or queue"], ["**201", "Answer the call ringing at 201"],
  ["*70", "Park a call: transfer it here, and take it from any phone with *701 to *709"], ["*80201", "Intercom: speak through the phone at 201"], ["*81300", "Announcement: speak through every phone in group 300"],
];

// ---- Answering -------------------------------------------------------------------------------

const RING = [["RING_ALL", "All at once"], ["SEQUENTIAL", "One after another"], ["ROUND_ROBIN", "Take turns"], ["RANDOM", "In random order"]];
const SHARE = [["RINGALL", "All at once"], ["ROUND_ROBIN", "Take turns"]];

/** Give something that is not a phone a number people can dial. */
function numberField(ref) {
  const e = ref && D.extensions.find((x) => routeOf(x) === ref);
  const i = text(e && e.number, { inputmode: "numeric", pattern: "[0-9]{1,12}", placeholder: "none" });
  const f = field("Number to dial", i, "Optional. Lets people inside call it directly.");
  f.save = async (r, label) => {
    if (e && !i.value) return api("DELETE", "/extensions/" + e.id);
    if (!i.value) return;
    const body = { number: i.value, label, destination_ref: r };
    if (e) await api("PATCH", "/extensions/" + e.id, body); else await api("POST", "/extensions", body);
  };
  return f;
}
const dialled = (ref) => { const e = D.extensions.find((x) => routeOf(x) === ref); return e && e.number; };

function editGroup(g) {
  const label = text(g && g.label, { required: true, placeholder: "Sales" }), strategy = choice(g && g.strategy, RING);
  const members = destinations(g && g.members, ["People"]), secs = text((g && g.ring_seconds) || 20, { type: "number", min: 5, max: 300 });
  const after = destination(g && g.no_answer_ref, { none: "Voicemail of the number dialled" }), num = numberField(g && "ringgroup:" + g.id);
  form(g ? "Edit group" : "Add a group", "Several phones that ring together.", [field("Name", label), num, field("Phones", members), field("Ring them", strategy), field("Seconds to ring", secs), field("If nobody answers", after)], async () => {
    const body = { label: label.value, strategy: strategy.value, members: members.refs(), ring_seconds: Number(secs.value), no_answer_ref: after.ref() || null };
    if (!body.members.length) throw new Error("Choose at least one phone.");
    const r = g ? await api("PATCH", "/ring-groups/" + g.id, body) : await api("POST", "/ring-groups", body);
    await num.save("ringgroup:" + r.id, label.value);
  });
}

function editQueue(q) {
  const label = text(q && q.label, { required: true, placeholder: "Support" }), strategy = choice(q && q.strategy, SHARE);
  const members = destinations(q && q.members, ["People"]), mins = text(q && q.max_wait_ms ? q.max_wait_ms / 60000 : 5, { type: "number", min: 0.5, max: 120, step: 0.5 });
  const after = destination(q && q.overflow_ref, { none: "Hang up" }), num = numberField(q && "queue:" + q.id);
  const place = tick("Tell callers how many are before them", !q || q.tell_position !== false), offer = tick("Offer to call back", q && q.callback_object_id), said = sound(q && q.callback_object_id);
  const saying = field("What callers hear", said, "Record something like “To be called back, press 1. You keep your place.”");
  const hint = () => (saying.hidden = !offer.box.checked); offer.box.onchange = hint; hint();
  form(q ? "Edit queue" : "Add a queue", "Callers hear music until somebody is free.", [field("Name", label), num, field("Who answers", members), field("Ring them", strategy), field("Longest wait (minutes)", mins), field("After that", after), place, offer, saying], async () => {
    const body = { label: label.value, strategy: strategy.value, members: members.refs(), max_wait_ms: Math.round(mins.value * 60000), overflow_ref: after.ref() || null, tell_position: place.box.checked, callback_object_id: null };
    if (!body.members.length) throw new Error("Choose at least one person.");
    if (offer.box.checked && !(body.callback_object_id = (await said.id_()) || null)) throw new Error("Choose the recording that offers to call back.");
    const r = q ? await api("PATCH", "/queues/" + q.id, body) : await api("POST", "/queues", body);
    await num.save("queue:" + r.id, label.value);
  });
}

/** Any audio file the browser can read, as 8 kHz μ-law, which is what phones play. */
async function phoneAudio(file) {
  const Ctx = window.OfflineAudioContext || window.webkitOfflineAudioContext;
  let src;
  try { src = await new Ctx(1, 1, 44100).decodeAudioData(await file.arrayBuffer()); }
  catch (e) { throw new Error("That file is not audio the browser can read. Try MP3 or WAV."); }
  const ctx = new Ctx(1, Math.ceil(src.duration * 8000), 8000), node = ctx.createBufferSource();
  node.buffer = src; node.connect(ctx.destination); node.start();
  const pcm = (await ctx.startRendering()).getChannelData(0);
  return Uint8Array.from(pcm, (x) => {
    let s = Math.max(-1, Math.min(1, x)) * 32767;
    const sign = s < 0 ? 0x80 : 0;
    s = Math.min(Math.abs(s) + 132, 32767);
    const exp = Math.max(0, 31 - Math.clz32(s) - 7);
    return ~(sign | (exp << 4) | ((s >> (exp + 3)) & 15)) & 0xff;
  });
}
/** Choose a sound. `.id()` uploads it if there is a new one. */
function sound(existing) {
  const file = h("input", { type: "file", accept: "audio/*" });
  const box = h("div", null, file, existing && h("div", { cls: "help" }, "One is set already; choose a file to replace it. ", player("/objects/" + existing + "/content", "Listen")));
  box.id_ = async () => {
    if (!file.files[0]) return existing;
    return (await api("POST", "/objects?kind=OTHER", await phoneAudio(file.files[0]), "audio/basic")).id;
  };
  return box;
}

function editMenu(m) {
  const label = text(m && m.label, { required: true, placeholder: "Main menu" }), prompt = sound(m && m.prompt_object_id);
  const secs = text(m && m.timeout_ms ? m.timeout_ms / 1000 : 6, { type: "number", min: 2, max: 60 }), num = numberField(m && "ivr:" + m.id);
  const invalid = choice(m && m.invalid_action === "hangup" ? "hangup" : "repeat", [["repeat", "Play the menu again"], ["hangup", "Hang up"]]);
  const box = h("div");
  const add = (k, v) => {
    const key = choice(k, [..."1234567890*#"].map((x) => [x, "Press " + x])), d = destination(v);
    key.style.width = "104px"; key.style.flex = "none"; d.style.flex = "1"; key.setAttribute("aria-label", "Key");
    const line = h("div", { cls: "line" }, key, d, h("button", { type: "button", "aria-label": "Remove", onclick: () => line.remove() }, "✕"));
    line.pair = () => [key.value, d.ref()];
    box.insertBefore(line, more);
  };
  const more = h("button", { type: "button", onclick: () => add(String(box.querySelectorAll(".line").length + 1)) }, "+ Add a choice");
  box.append(more);
  Object.entries((m && m.options) || { 1: "" }).forEach(([k, v]) => add(k, v));
  form(m ? "Edit menu" : "Add a menu", "“For sales, press 1…”", [
    field("Name", label), num, field("Announcement", prompt, "What callers hear. MP3 or WAV. Without one they hear a tone."),
    field("Choices", box), field("Seconds to wait for a key", secs), field("If they press nothing, or a wrong key", invalid),
  ], async () => {
    const pairs = [...box.querySelectorAll(".line")].map((l) => l.pair()).filter(([, v]) => v);
    if (!pairs.length) throw new Error("Add at least one choice.");
    if (new Set(pairs.map(([k]) => k)).size < pairs.length) throw new Error("Two choices use the same key.");
    const body = { label: label.value, options: Object.fromEntries(pairs), timeout_ms: Math.round(secs.value * 1000), invalid_action: invalid.value };
    const id = await prompt.id_();
    if (id) body.prompt_object_id = id;
    const r = m ? await api("PATCH", "/ivrs/" + m.id, body) : await api("POST", "/ivrs", body);
    await num.save("ivr:" + r.id, label.value);
  });
}

const DAYS = [["MON", "Mon"], ["TUE", "Tue"], ["WED", "Wed"], ["THU", "Thu"], ["FRI", "Fri"], ["SAT", "Sat"], ["SUN", "Sun"]];

/** The parts of a call flow made here, or null if it was made some other way. */
function hoursOf(f) {
  const g = f.graph || {}, n = Object.fromEntries((g.nodes || []).map((x) => [x.id, x]));
  if (!n.hours || !n.open || !n.closed || (g.nodes || []).length !== (n.message ? 4 : 3) || g.entry !== "hours") return null;
  return { hours: n.hours, open: n.open.destination_ref, closed: n.closed.destination_ref, message: n.message && n.message.object_id };
}
async function saveHours(f, name, { hours, open, closed, message }) {
  const graph = {
    entry: "hours",
    nodes: [{ ...hours, id: "hours", type: "HOURS" }, { id: "open", type: "GOTO", destination_ref: open }, { id: "closed", type: "GOTO", destination_ref: closed }],
    edges: [{ from: "hours", to: "open", on: "open" }, { from: "hours", to: message ? "message" : "closed", on: "closed" }],
  };
  if (message) { graph.nodes.push({ id: "message", type: "PLAY", object_id: message }); graph.edges.push({ from: "message", to: "closed" }); }
  const r = f ? await api("PATCH", "/call-flows/" + f.id, { name, graph }) : await api("POST", "/call-flows", { name, graph });
  await api("POST", `/call-flows/${r.id}/publish`, {});
  return r;
}

function editHours(f) {
  const was = f ? hoursOf(f) : { hours: { weekly: [{ days: ["MON", "TUE", "WED", "THU", "FRI"], from: "09:00", to: "17:00" }] } };
  const name = text(f && f.name, { required: true, placeholder: "Office" }), num = numberField(f && "callflow:" + f.id);
  const weekly = h("div");
  const add = (w) => {
    const days = DAYS.map(([d, t]) => { const l = tick(t, w.days.includes(d)); l.day = d; return l; });
    const from = text(w.from, { type: "time", required: true, "aria-label": "Opens" }), to = text(w.to, { type: "time", required: true, "aria-label": "Closes" });
    const line = h("div", { cls: "hours" }, h("div", { cls: "days" }, days), h("div", { cls: "line" }, from, "to", to, h("button", { type: "button", "aria-label": "Remove", onclick: () => line.remove() }, "✕")));
    line.read = () => ({ days: days.filter((l) => l.box.checked).map((l) => l.day), from: from.value, to: to.value });
    weekly.insertBefore(line, more);
  };
  const more = h("button", { type: "button", onclick: () => add({ days: [], from: "09:00", to: "12:00" }) }, "+ Add hours");
  weekly.append(more); (was.hours.weekly || []).forEach(add);
  const holidays = h("textarea", { rows: 3, placeholder: "12-25 Christmas Day\n2027-03-26 Good Friday" });
  holidays.value = (was.hours.holidays || []).map((x) => (x.date || x) + (x.name ? " " + x.name : "")).join("\n");
  const here = Intl.DateTimeFormat().resolvedOptions().timeZone, now = was.hours.timezone || here;
  const zones = [...new Set([now, here, ...(Intl.supportedValuesOf ? Intl.supportedValuesOf("timeZone") : [])])];
  const zone = choice(now, zones.map((z) => [z, z.replace(/_/g, " ")]));
  const open = destination(was.open), closed = destination(was.closed), message = sound(was.message);
  form(f ? "Edit opening hours" : "Add opening hours", "Calls go to one place when you are open and another when you are closed.", [
    field("Name", name), num, h("div", { cls: "field" }, h("label", null, "Open"), weekly),
    field("When open, calls go to", open), field("When closed, calls go to", closed),
    field("Announcement when closed", message, "Optional, played first. MP3 or WAV."),
    field("Holidays", holidays, "One date on each line, closed all day. Without a year it is every year."), field("Time zone", zone),
  ], async () => {
    const lines = [...weekly.querySelectorAll(".hours")].map((l) => l.read());
    if (lines.some((l) => !l.days.length)) throw new Error("Tick at least one day for each line of hours.");
    const dates = holidays.value.split("\n").map((l) => l.trim()).filter(Boolean).map((l) => {
      const m = l.match(/^((?:\d{4}-)?\d{2}-\d{2})\s*(.*)$/);
      if (!m) throw new Error("“" + l + "” does not start with a date like 12-25 or 2027-03-26.");
      return m[2] ? { date: m[1], name: m[2] } : { date: m[1] };
    });
    const hours = { timezone: zone.value, weekly: lines, holidays: dates };
    if (was.hours.override) hours.override = was.hours.override;
    const parts = { hours, open: chosen(open, "where calls go when open"), closed: chosen(closed, "where calls go when closed") };
    parts.message = await message.id_();
    const r = await saveHours(f, name.value, parts);
    await num.save("callflow:" + r.id, name.value);
  });
}

function hoursRow(f) {
  const mine = hoursOf(f), status = D.flowStatus.find((s) => s.call_flow_id === f.id), forced = mine && mine.hours.override;
  const set = (label, override, said) => button(label, () => saveHours(f, f.name, { ...mine, hours: { ...mine.hours, override } }).then(() => said));
  const times = mine && mine.hours.weekly.map((w) => w.days.map((d) => DAYS.find(([x]) => x === d)[1]).join(", ") + " " + w.from + "–" + w.to).join(" · ");
  return row({
    num: dialled("callflow:" + f.id), title: named(f, "Opening hours"),
    sub: mine ? times + ". Open: " + where(mine.open) + ". Closed: " + where(mine.closed) : "A call flow made through the API",
    badges: status && badge((status.open ? "Open" : "Closed") + (forced ? " until you change it" : ""), status.open ? "ok" : "grey"),
    acts: [
      mine && (forced ? set("Follow the hours", undefined, "Following the hours again") : status && (status.open ? set("Close now", "CLOSED", "Closed until you change it") : set("Open now", "OPEN", "Open until you change it"))),
      mine && opens("Edit", () => editHours(f)), removes("“" + f.name + "”", () => removeWithNumber("callflow:" + f.id, "/call-flows/" + f.id)),
    ],
  });
}

function editRoom(r) {
  const label = text(r && r.name, { required: true, placeholder: "Weekly meeting" }), num = numberField(r && "conference:" + r.id);
  const pin = text(r && r.pin, { inputmode: "numeric", pattern: "[0-9]{4,12}", title: "4 to 12 digits", placeholder: "none" });
  form(r ? "Edit conference room" : "Add a conference room", "Everybody who calls it can talk to each other.", [
    field("Name", label), num, field("PIN", pin, "Asked of people calling from outside. To let them call in, send one of your outside numbers here, or a menu choice."),
  ], async () => {
    const body = { name: label.value, pin: pin.value || null };
    const made = r ? await api("PATCH", "/conferences/" + r.id, body) : await api("POST", "/conferences", body);
    await num.save("conference:" + made.id, label.value);
  });
}

async function removeWithNumber(ref, path) {
  await api("DELETE", path);
  const e = D.extensions.find((x) => routeOf(x) === ref);
  if (e) await api("DELETE", "/extensions/" + e.id);
}

async function answeringTab() {
  await need(...PLACES, "routes", "flowStatus");
  const people = (l) => (l || []).map(where).join(", ") || "nobody yet";
  return [
    card("Groups", "Ring several phones at once.", [opens("Add group", () => editGroup(), "primary")], list(D.groups, (g) => row({
      num: dialled("ringgroup:" + g.id), title: named(g, "Group"), sub: (RING.find(([s]) => s === g.strategy) || ["", ""])[1] + ": " + people(g.members),
      acts: [opens("Edit", () => editGroup(g)), removes("group “" + named(g, "Group") + "”", () => removeWithNumber("ringgroup:" + g.id, "/ring-groups/" + g.id))],
    }), "No groups yet.")),
    card("Queues", "Callers wait, with music, until somebody is free.", [opens("Add queue", () => editQueue(), "primary")], list(D.queues, (q) => row({
      num: dialled("queue:" + q.id), title: named(q, "Queue"), sub: "Answered by " + people(q.members),
      acts: [opens("Edit", () => editQueue(q)), removes("queue “" + named(q, "Queue") + "”", () => removeWithNumber("queue:" + q.id, "/queues/" + q.id))],
    }), "No queues yet.")),
    card("Menus", "Let callers choose by pressing a key.", [opens("Add menu", () => editMenu(), "primary")], list(D.menus, (m) => row({
      num: dialled("ivr:" + m.id), title: named(m, "Menu"), sub: Object.entries(m.options || {}).map(([k, v]) => k + ": " + where(v)).join(" · "),
      acts: [opens("Edit", () => editMenu(m)), removes("menu “" + named(m, "Menu") + "”", () => removeWithNumber("ivr:" + m.id, "/ivrs/" + m.id))],
    }), "No menus yet.")),
    card("Conference rooms", "A number that several people call to talk together.", [opens("Add conference room", () => editRoom(), "primary")], list(D.rooms, (r) => row({
      num: dialled("conference:" + r.id), title: named(r, "Conference"), sub: [r.pin ? "PIN " + r.pin : "No PIN", r.participants.length && r.participants.length + " there now"].filter(Boolean).join(" · "),
      acts: [opens("Add somebody", () => inviteTo(r)), opens("Edit", () => editRoom(r)), removes("conference room “" + named(r, "Conference") + "”", () => removeWithNumber("conference:" + r.id, "/conferences/" + r.id))],
    }), "No conference rooms yet.")),
    card("Opening hours", "Send calls somewhere else at night, at weekends and on holidays.", [opens("Add opening hours", () => editHours(), "primary")], list(D.flows, hoursRow, "None yet: calls are treated the same at any hour.")),
  ];
}

// ---- Outside lines ---------------------------------------------------------------------------

function editLine(c) {
  const gw = c && D.gateways.find((g) => g.carrier_id === c.id), trunk = c && D.trunks.find((t) => t.carrier_id === c.id);
  const a = (trunk && trunk.auth) || {};
  const name = text(c && c.name, { required: true, placeholder: "My phone company" }), given = gw ? gw.address : "";
  const server = text(given.replace(/^sips?:/i, "").split(";")[0], { required: true, placeholder: "sip.example.com" });
  const wire = choice(/^sips:|transport=tls/i.test(given) ? "tls" : /transport=tcp/i.test(given) ? "tcp" : "", [["", "The usual way (UDP)"], ["tcp", "TCP"], ["tls", "Encrypted (TLS)"]]);
  const userName = text(a.username, { autocomplete: "off" }), pass = text("", { type: "password", autocomplete: "new-password", placeholder: a.username ? "unchanged" : "" });
  const callerId = text(a.caller_id, { type: "tel", placeholder: "+14155550100" }), from = text(a.accept_from, { placeholder: "203.0.113.0/24, 198.51.100.7" });
  const account = tick("Always send our username as the caller", a.from === "account");
  form(c ? "Edit outside line" : "Add an outside line", "Your phone company (SIP provider) gives you these.", [
    field("Name", name), field("Server", server, "Add :port if they gave you one."), field("Username", userName, "Leave empty if they know you by your address."), field("Password", pass),
    h("details", { open: !!(a.caller_id || a.accept_from || a.from || wire.value) }, h("summary", null, "More options"),
      field("Connection", wire, "Choose encrypted if your phone company offers it: nobody on the way can then listen in or see who is called."),
      field("Number to show when calling out", callerId, "For people who have no outside number of their own."),
      field("They also call from", from, "Other addresses of theirs, if calls to your numbers do not arrive."),
      h("div", { cls: "field" }, account, h("div", { cls: "help" }, "Some companies refuse calls without it."))),
  ], async () => {
    const u = userName.value.trim();
    if (u && !pass.value && !a.username) throw new Error("Give the password too.");
    if (!u && pass.value) throw new Error("Give the username too.");
    const auth = { username: u || null, caller_id: callerId.value.replace(/[^\d+]/g, "") || null, accept_from: from.value.trim() || null, from: account.box.checked ? "account" : null };
    if (pass.value || !u) auth.password = pass.value || null;
    const plain = server.value.trim().replace(/^sips?:/i, "").split(";")[0], address = wire.value ? `sip:${plain};transport=${wire.value}` : plain;
    if (c) {
      await api("PATCH", "/carriers/" + c.id, { name: name.value });
      await (trunk ? api("PATCH", "/trunks/" + trunk.id, { auth }) : api("POST", "/trunks", { carrier_id: c.id, auth }));
      await (gw ? api("PATCH", "/gateways/" + gw.id, { address }) : api("POST", "/gateways", { carrier_id: c.id, kind: "SIP", address }));
      return;
    }
    const made = await api("POST", "/carriers", { name: name.value, kind: "SIP_TRUNK" });
    try {
      await api("POST", "/trunks", { carrier_id: made.id, auth: Object.fromEntries(Object.entries(auth).filter(([, v]) => v)) });
      await api("POST", "/gateways", { carrier_id: made.id, kind: "SIP", address });
    } catch (e) { await removeLine(made.id); throw e; }
  });
}
async function removeLine(id) {
  await need("gateways", "trunks", "dids");
  for (const [l, p] of [["gateways", "/gateways/"], ["trunks", "/trunks/"], ["dids", "/dids/"]])
    for (const x of D[l].filter((y) => y.carrier_id === id)) await api("DELETE", p + x.id);
  await api("DELETE", "/carriers/" + id);
}
function editNumber(d) {
  const n = text(d && d.e164, { required: true, type: "tel", placeholder: "+14155550100" }), dest = destination(d && d.destination_ref);
  const line = choice(d && d.carrier_id, D.carriers.map((c) => [c.id, c.name]));
  form(d ? "Edit number" : "Add a phone number", "One of your outside numbers, and who answers it.", [field("Number", n, "With country code, starting with +."), field("From", line), field("Calls go to", dest)], async () => {
    const e164 = n.value.replace(/[^\d+]/g, "");
    if (!/^\+\d{6,15}$/.test(e164)) throw new Error("Write the number with its country code, like +14155550100.");
    const body = { e164, carrier_id: line.value, destination_ref: chosen(dest, "where calls go") };
    if (d && d.e164 === e164) return void (await api("PATCH", "/dids/" + d.id, body));
    await api("POST", "/dids", body);
    if (d) await api("DELETE", "/dids/" + d.id);
  });
}

/** A calling rule in words. */
function ruleText(p) {
  const [kind, name] = p.subject.split(":"), c = p.conditions || {}, can = p.effect === "ALLOW" ? " may call " : " may not call ";
  const what = c.numbers ? c.numbers.map((n) => (n.endsWith("*") ? "numbers starting with " + n.slice(0, -1) : extName(n))).join(", ")
    : c.destinations ? c.destinations.map((d) => ({ INTERNAL: "inside", NATIONAL: "outside numbers", INTERNATIONAL: "abroad" }[d.toUpperCase()])).join(" or ") : "anyone";
  if (kind === "caller") return "Calls from " + name + (p.effect === "ALLOW" ? " are let in" : " are blocked");
  if (kind === "route") return "Everybody" + can + { INTERNAL: "inside", NATIONAL: "outside numbers", INTERNATIONAL: "abroad" }[name.toUpperCase()];
  return (kind === "*" ? "Everybody" : name.endsWith("*") ? "Extensions starting with " + name.slice(0, -1) : extName(name)) + can + what;
}
function addRule() {
  const kind = choice("caller", [["caller", "Block calls from a number"], ["*", "Nobody may call a number"], ["extension", "Some extensions may not call a number"]]);
  const from = text("", { placeholder: "1*" }), num = text("", { type: "text", required: true, placeholder: "+1900*" });
  const who = field("Which extensions", from, "An extension, or its first digits and * for all that start with them.");
  const draw = () => (who.hidden = kind.value !== "extension"); kind.addEventListener("change", draw); draw();
  form("Add a calling rule", null, [field("What", kind), who, field("Number", num, "Outside numbers with country code. End with * to mean every number that starts like this.")], async () => {
    const n = num.value.replace(/[\s()-]/g, "");
    if (!/^\+?\d*\*?$/.test(n) || n.length < 2) throw new Error("Write a number, like +14155550100 or +1900*.");
    if (kind.value === "extension" && !/^\d+\*?$/.test(from.value.trim())) throw new Error("Say which extensions, like 101 or 1*.");
    const body = { effect: "DENY", priority: 200, subject: kind.value === "caller" ? "caller:" + n : kind.value === "*" ? "*" : "extension:" + from.value.trim() };
    if (kind.value !== "caller") body.conditions = { numbers: [n] };
    await api("POST", "/policies", body);
  });
}

/** How an outside line is doing: [word, colour, what is wrong]. */
function lineState(c) {
  const gws = D.gateways.filter((g) => g.carrier_id === c.id);
  if (!gws.length) return ["No server", "err", "Edit it to say where the phone company's server is"];
  if (gws.every((g) => g.enabled === false)) return ["Off", "grey"];
  const seen = D.lineStatus.filter((s) => gws.some((g) => g.id === s.gateway_id));
  if (!seen.length) return ["Checking…", "grey"];
  const good = seen.find((s) => s.answering && (s.login === "OK" || s.login === "NONE"));
  if (good) return ["Working", "ok"];
  return ["Not working", "err", (seen.find((s) => s.problem) || {}).problem || "it is not answering"];
}

async function linesTab() {
  await need(...PLACES, "carriers", "gateways", "trunks", "dids", "lineStatus", "policies");
  const rules = D.policies.filter((p) => !(p.subject.startsWith("extension:") && limitName(p)));
  return [
    card("Outside lines", "Connections to the phone companies that carry your calls. If one is down, the next is tried.", [opens("Add outside line", () => editLine(), "primary")], list(D.carriers, (c) => {
      const gws = D.gateways.filter((g) => g.carrier_id === c.id), on = gws.some((g) => g.enabled !== false);
      const [state, colour, problem] = lineState(c);
      return row({
        title: c.name, sub: problem ? "Problem: " + problem : gws.map((g) => g.address).join(", "), badges: badge(state, colour),
        acts: [
          opens("Edit", () => editLine(c)),
          gws.length > 0 && button(on ? "Turn off" : "Turn on", async () => { for (const g of gws) await api("PATCH", "/gateways/" + g.id, { enabled: !on }); return on ? "Turned off" : "Turned on"; }),
          removes("“" + c.name + "” and its phone numbers", () => removeLine(c.id)),
        ],
      });
    }, "No outside lines yet, so only calls between your own phones work. Emergency calls need one too.")),
    card("Phone numbers", "Your outside numbers, and who answers them. A person's own number is also what they show when they call out.", [D.carriers.length > 0 && opens("Add number", () => editNumber(), "primary")],
      list(D.dids, (d) => row({ title: d.e164, sub: "Goes to " + where(d.destination_ref), acts: [opens("Edit", () => editNumber(d)), removes("number " + d.e164, () => api("DELETE", "/dids/" + d.id))] }), "No numbers yet.")),
    card("Calling rules", "Block numbers. How far one person may call is set under People & phones. Emergency calls always work.", [opens("Add rule", addRule, "primary")],
      list(rules, (p) => row({ title: ruleText(p), acts: removes("this rule", () => api("DELETE", "/policies/" + p.id)) }), "No rules yet.")),
  ];
}

// ---- Messages --------------------------------------------------------------------------------

/** Audio needs the session to fetch, so load it when asked. */
function player(path, label) {
  const box = h("span");
  box.append(h("button", { type: "button", onclick: async () => {
    try { box.replaceChildren(h("audio", { controls: true, autoplay: true, src: URL.createObjectURL(await api("GET", path)) })); }
    catch (e) { toast(e.message, true); }
  } }, label || "▶ Play"));
  return box;
}

async function messagesTab() {
  await need(...PLACES, "voicemails", "recordings", "calls");
  const calls = new Map(D.calls.map((c) => [c.id, c]));
  return h("div", { cls: "two" },
    card("Voicemail", "People also hear theirs by dialling *97 from their phone.", null, list(D.voicemails, (v) => {
      const c = calls.get(v.call_id);
      return row({ title: (v.mailbox ? "For " + extName(v.mailbox, v.created_at) : "Message") + (c ? ", from " + where(c.from_ref, c.created_at) : ""), sub: time(v.created_at) + (v.duration_ms ? " · " + duration(v.duration_ms) : ""),
        badges: !v.read && badge("New", "info"), acts: [player(`/voicemails/${v.id}/content`), !v.read && button("Mark heard", () => api("POST", `/voicemails/${v.id}/read`, {}).then(() => "Marked heard"))] });
    }, "No messages.")),
    card("Call recordings", "Kept if you turn on recording under Settings.", null, list(D.recordings, (r) => {
      const c = calls.get(r.call_id);
      return row({ title: c ? callTitle(c) : "Recording", sub: time(r.created_at) + (r.duration_ms ? " · " + duration(r.duration_ms) : ""), acts: player(`/recordings/${r.id}/content`) });
    }, "No recordings.")));
}

// ---- System ----------------------------------------------------------------------------------

/** What an automation can wait for: [words, event, conditions]. */
const WHENS = {
  phone: ["A phone goes off line", "RegistrationLost"],
  line: ["An outside line stops working", "GatewayOffline"],
  lineBack: ["An outside line works again", "GatewayRecovered"],
  emergency: ["Somebody calls an emergency number", "CallStarted", { emergency: true }],
  missed: ["A call is not answered", "CallNoAnswer"],
  voicemail: ["Somebody leaves a voicemail", "VoicemailReceived"],
  sound: ["A call had poor sound", "MediaQualityReported", { mos: { below: 3.1 } }],
  pin: ["Somebody enters a wrong PIN", "AuthenticationFailed"],
};
const whenOf = (a) => Object.keys(WHENS).find((k) => {
  const { extension, ...rest } = a.trigger.where || {};
  return WHENS[k][1] === a.trigger.event && JSON.stringify(WHENS[k][2] || {}) === JSON.stringify(rest);
});
function editAlert(a) {
  const now = a ? whenOf(a) : "phone", when = choice(now, Object.entries(WHENS).map(([k, [t]]) => [k, t]));
  const which = choice(a && (a.trigger.where || {}).extension, [["", "Any phone"], ...D.extensions.map((e) => [e.number, extName(e.number)])]);
  const how = choice(a && a.action.kind === "webhook" ? "webhook" : "email", [["email", "Send an email"], ["webhook", "Tell another program"]]);
  const to = text(a && (a.action.to || a.action.url), { required: true }), whichField = field("Which phone", which), toField = field("To", to);
  const draw = () => {
    whichField.hidden = when.value !== "phone";
    to.placeholder = how.value === "email" ? "you@example.com" : "https://…";
    toField.querySelector("label").textContent = how.value === "email" ? "To" : "Web address to send it to";
  };
  when.addEventListener("change", draw); how.addEventListener("change", draw); draw();
  form(a ? "Change alert" : "Add an alert", null, [field("When", when), whichField, field("Then", how), toField], async () => {
    const [, event, cond] = WHENS[when.value], where = { ...cond, ...(when.value === "phone" && which.value && { extension: which.value }) };
    const action = how.value === "email" ? { kind: "email", to: to.value.trim() } : { kind: "webhook", url: to.value.trim() };
    const made = await api("POST", "/automations", { trigger: { event, where }, action, enabled: true });
    if (a) await api("DELETE", "/automations/" + a.id).catch(async (e) => { await api("DELETE", "/automations/" + made.id); throw e; });
  });
}
function alertRow(a) {
  const k = whenOf(a), ext = (a.trigger.where || {}).extension;
  const title = k === "phone" && ext ? extName(ext) + " goes off line" : k ? WHENS[k][0] : a.trigger.event;
  const act = a.action.kind === "email" ? "Email " + a.action.to : a.action.kind === "webhook" ? "Tell " + a.action.url : "Queue work: " + a.action.job;
  return row({ title, sub: act, badges: !a.enabled && badge("Off", "grey"), acts: [
    k && a.action.kind !== "ai_job" && opens("Edit", () => editAlert(a)),
    button(a.enabled ? "Turn off" : "Turn on", () => api("PATCH", "/automations/" + a.id, { enabled: !a.enabled }).then(() => (a.enabled ? "Turned off" : "Turned on"))),
    removes("this alert", () => api("DELETE", "/automations/" + a.id)),
  ] });
}

// ---- other programs --------------------------------------------------------------------------

const EVERYTHING = __CAPABILITIES__;
/** What another program may do, in words. What is not here comes only with everything. */
const MAY = [
  ["Check people in and out of rooms and desks", "desks.manage"], ["See calls: who, when and with whom", "calls.view"], ["Place calls", "calls.originate"],
  ["Transfer, hold and end calls", "calls.control"], ["Voicemail", "voicemail.view"], ["Call recordings", "recordings.view"],
  ["See which phones are connected", "devices.view"], ["Add, change and delete extensions", "numbering.manage"],
  ["Change groups, queues, menus and forwarding", "routing.manage"], ["Conferences", "conf.manage"], ["Outside lines", "carriers.manage"],
  ["See what calls cost", "billing.view"], ["Be told of everything that happens", "integrations.manage"],
];
const ROLES = {
  desk: ["Check people in and out", ["desks.manage"]],
  calls: ["See, place and end calls, and see voicemail", ["calls.view", "calls.originate", "calls.control", "voicemail.view", "devices.view"]],
  both: ["Check people in and out, and handle calls and voicemail", ["desks.manage", "calls.view", "calls.originate", "calls.control", "voicemail.view", "devices.view"]],
  look: ["Only look: calls, voicemail, phones and costs", ["calls.view", "voicemail.view", "devices.view", "billing.view"]],
  all: ["Everything but giving access, the settings and backups", EVERYTHING],
};
const roleOf = (caps) => (Object.values(ROLES).find(([, c]) => c.length === caps.length && c.every((x) => caps.includes(x))) || [caps.map((c) => (MAY.find(([, m]) => m === c) || [c])[0]).join("; ") || "Only see the phones' names and numbers"])[0];
/** Choosing what a program may do. */
function mayDo() {
  const how = choice("", [["", "Choose…"], ...Object.entries(ROLES).map(([k, [t]]) => [k, t]), ["own", "Choose one by one"]]);
  const ticks = MAY.map(([t, c]) => Object.assign(tick(t), { cap: c })), own = h("div", { hidden: true }, ticks);
  how.onchange = () => (own.hidden = how.value !== "own");
  const node = [field("It may", how, "Give it no more than it needs. It can always see the phones' names and numbers."), own];
  return { node, get: () => {
    if (!how.value) throw new Error("Choose what it may do.");
    return how.value === "own" ? ticks.filter((t) => t.box.checked).map((t) => t.cap) : ROLES[how.value][1];
  } };
}
const copies = (label, what) => h("button", { type: "button", onclick: async (ev) => {
  const b = ev.currentTarget;
  try { await navigator.clipboard.writeText(what); b.textContent = "Copied"; } catch { prompt("Copy this:", what); }
} }, label);
const codeLine = (what) => h("div", { cls: "line" }, h("code", { cls: "long" }, what), copies("Copy", what));

function makeKey() {
  const name = text("", { required: true, maxlength: 80, placeholder: "Booking system" }), may = mayDo();
  const until = text("", { type: "date" });
  form("Let another program in", null, [field("What is it for?", name), may.node, field("Until", until, "Empty: until you withdraw it.")], async () => {
    const end = until.value && new Date(until.value + "T00:00");
    if (end) end.setDate(end.getDate() + 1);
    const made = await api("POST", "/api-keys", { name: name.value.trim(), capabilities: may.get(), ...(end && { expires_at: end.toISOString() }) });
    setTimeout(() => showKey(made));
    return "Made";
  }, "Make a key");
}
function showKey(k) {
  form("The key for “" + k.name + "”", "Copy it now: it cannot be shown again. Whoever has it can do what you allowed.", [
    codeLine(k.key),
    h("h4", null, "For a program that uses the API"),
    h("p", { cls: "hint" }, "It goes with every request, as shown here. ", h("a", { href: "#", onclick: (ev) => { ev.preventDefault(); api("GET", "/openapi.json").then((d) => keep(new Blob([JSON.stringify(d, null, 1)]), "commos-openapi.json")).catch((e) => toast(e.message, true)); } }, "Download the API's description"), "."),
    codeLine(`curl -H "Authorization: Bearer ${k.key}" ${location.origin}/v1/extensions`),
    h("h4", null, "For an assistant (MCP)"),
    h("p", { cls: "hint" }, "The address is ", h("code", null, location.origin + "/mcp"), ", with the same header. In Claude Code:"),
    codeLine(`claude mcp add --transport http commos ${location.origin}/mcp --header "Authorization: Bearer ${k.key}"`),
  ], null);
}
async function programsCard() {
  const keys = await all("/api-keys");
  return card("Other programs", "Let a booking system, a customer database or an assistant use the phone system. Assistants that speak MCP can also ask for access by themselves: give them the address " + location.origin + "/mcp.", opens("Let a program in", makeKey, "primary"),
    list(keys, (k) => {
      const ended = k.expires_at && new Date(k.expires_at) < new Date();
      return row({
        title: k.name, sub: [roleOf(k.capabilities), k.last_used_at ? "Last used " + time(k.last_used_at) : "Not used yet", k.expires_at && !ended && "Until " + time(k.expires_at)].filter(Boolean).join(" · "),
        badges: ended && badge("Expired", "grey"),
        acts: button("Withdraw", async () => { if (!confirm("Withdraw the key of “" + k.name + "”? It stops working at once.")) return false; await api("DELETE", "/api-keys/" + k.id); return "Withdrawn"; }, "danger"),
      });
    }, "None yet."));
}
/** A program has sent somebody here to ask for access. */
async function allowTab() {
  const q = location.hash.split("?").slice(1).join("?"), asked = Object.fromEntries(new URLSearchParams(q)), who = await api("GET", "/api-keys/allow?" + q), may = mayDo();
  const go = async (more) => {
    const { go: to } = await api("POST", "/api-keys/allow", { ...asked, ...more });
    $("main").replaceChildren(card(more.refuse ? "Refused" : "“" + who.asks + "” may come in", "You can close this page and go back to where you came from.", null));
    location.href = to;
    return false;
  };
  return [card("“" + who.asks + "” asks to use this phone system", null, null, h("div", { cls: "ask" },
    h("p", null, "Go on only if you have just started this yourself. The answer goes to ", h("b", null, /:$/.test(who.to) ? "the app “" + who.to.slice(0, -1) + "” on this device" : /^(localhost|127\.|\[::1)/.test(who.to) ? "a program on this computer" : who.to), "."),
    may.node, h("div", { cls: "formacts" }, button("Refuse", () => go({ refuse: true })), button("Allow", () => go({ capabilities: may.get() }), "primary"))))];
}

const THINGS = { "api-keys": "access for", extensions: "extension", "ring-groups": "group", queues: "queue", ivrs: "menu", "call-flows": "opening hours", conferences: "conference", forwardings: "forwarding", carriers: "outside line", gateways: "outside line's server", trunks: "outside line's settings", dids: "phone number", policies: "calling rule", users: "person", devices: "phone", automations: "alert", objects: "file", webhooks: "webhook", calls: "call", routes: "route", backups: "backup", "blocked-addresses": "blocked address", certificates: "certificate", organisations: "organisation" };
const DID = { create: "added", change: "changed", delete: "deleted", hangup: "ended", "check-out": "checked out", activate: "made active", deactivate: "deleted", replace: "uploaded", restore: "restored", renew: "renewed", revoke: "withdrawn", pin: "given a new PIN or none" };
function deedRow(d) {
  const about = d.action.startsWith("backups.") ? "" : d.target_name || (D.users.find((u) => "users/" + u.id === d.target_ref) || {}).display_name, cut = d.action.lastIndexOf("."), thing = d.action.slice(0, cut), verb = d.action.slice(cut + 1);
  const title = d.action === "admin.login" ? "Signed in" : d.action === "admin.login-refused" ? "Wrong administrator password"
    : d.action === "api-keys.allow.create" ? (about ? "Allowed “" + about + "” in" : "Refused a program access")
    : d.action === "billing.exports.create" ? "Downloaded the list of calls"
    : d.action === "settings.change" ? "Settings changed: " + about.split(", ").map((k) => (OPTIONS.find((o) => o.key === k) || { label: k }).label).join(", ")
    : d.action === "settings.apply.create" ? "Restarted the phone system" : d.action === "settings.test-email.create" ? "Sent a test email"
    : ((THINGS[thing] || thing) + " " + (about ? "“" + (thing === "calls" ? user(about) : about) + "” " : "") + (DID[verb] || verb.replace(/-/g, " "))).replace(/^./, (c) => c.toUpperCase());
  const [who, ip] = d.actor_ref.split("@"), person = (D.users.find((u) => "user:" + u.id === who) || {}).display_name;
  return row({ title, sub: time(d.at) + " · " + (person || (who.startsWith("key:") && who.slice(4) + ", a program") || { admin: "Administrator", service: "Another program" }[who] || who) + (ip ? " · from " + ip : ""), badges: verb === "login-refused" && badge("Refused", "err") });
}

// ---- System ----------------------------------------------------------------------------------

function restoreBackup(b) {
  const pass = text("", { type: "password", autocomplete: "off", placeholder: "the one in this system's settings" });
  form("Restore the backup of " + time(b.made_at), "Everything goes back to how it was then: phones, people, menus, messages and settings. Calls end, and the phone system is away for about ten seconds. What is replaced is kept on the box, in the folder “before-restore”.",
    [b.encrypted && field("Password", pass, "Only needed if it was made with another password.")], async () => {
      await api("POST", `/backups/${b.name}/restore`, { password: pass.value || null });
      waitForIt();
      return "Restoring…";
    }, "Restore");
}
/** After a restart: come back when the system does. */
async function waitForIt() {
  const pause = (ms) => new Promise((r) => setTimeout(r, ms));
  const started = () => fetch("/info").then((r) => r.json()).then((i) => i.started_at).catch(() => null);
  const before = await started();
  for (let i = 0; i < 120; i++) {
    await pause(1000);
    const now = await started();
    if (now && now !== before) return void location.reload();
  }
  toast("It has not come back. Look at the box itself.", true);
}
async function uploadBackup() {
  const file = h("input", { type: "file", accept: ".gz,.enc" });
  form("Bring in a backup", "One you downloaded earlier, from this box or another. Nothing changes until you restore it.", [field("File", file)], async () => {
    if (!file.files[0]) throw new Error("Choose a file.");
    await api("PUT", "/backups", file.files[0], "application/octet-stream");
    return "Uploaded";
  }, "Upload");
}
function backUp() {
  const recordings = tick("With call recordings");
  form("Back up now", "Calls go on as usual.", [recordings, h("div", { cls: "help hint" }, "Recordings can make it very large.")], async () => {
    await api("POST", "/backups", { recordings: recordings.box.checked });
    return "Backed up";
  }, "Back up");
}
const backupRow = (b) => row({
  title: time(b.made_at), sub: [b.automatic ? "Nightly" : b.name.includes("uploaded") ? "Uploaded" : "Made by hand", size(b.size)].join(" · "), badges: b.encrypted && badge("Encrypted", "ok"),
  acts: [button("Download", async () => { keep(await api("GET", `/backups/${b.name}/content`), b.name); return "Downloaded"; }), opens("Restore", () => restoreBackup(b)), removes("the backup of " + time(b.made_at), () => api("DELETE", "/backups/" + b.name))],
});

function editOrganisation(o) {
  const name = text(o && o.name, { required: true, placeholder: "Acme" }), domain = text(o && (o.settings || {}).sip_domain, { placeholder: "phones.acme.example" });
  form(o ? "Edit organisation" : "Add an organisation", o ? null : "It gets its own extensions, outside lines, menus and calls, apart from everybody else's on this box. The numbers may be the same.", [
    field("Name", name), field("Domain", domain, "Their phones log in with it. It may be left empty: phones set up automatically do not need one."),
  ], async () => {
    const settings = { ...((o && o.settings) || {}), sip_domain: domain.value.trim() || null }, body = { name: name.value.trim(), settings };
    if (o) return void (await api("PATCH", "/organisations/" + o.id, body));
    const slug = body.name.toLowerCase().normalize("NFKD").replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "") || "org-" + Date.now().toString(36);
    await api("POST", "/organisations", { ...body, slug });
    return "Added. Choose it at the top of the page to set it up.";
  });
}
function lookAfter(id) {
  org = id;
  sessionStorage.setItem("org", id);
  $("main").replaceChildren();
  return show();
}
/** Choose whose phone system this is, if there is more than one on the box. */
async function whose() {
  const all_ = await all("/organisations");
  if (org && !all_.some((o) => o.id === org)) lookAfter("");
  const mine = all_.find((o) => OWNER === o.id), rest = all_.filter((o) => o.id !== OWNER).sort((a, b) => a.name.localeCompare(b.name));
  const s = rest.length && choice(org, [["", (mine && mine.name) || "This box"], ...rest.map((o) => [o.id, o.name])]);
  if (s) { s.setAttribute("aria-label", "Organisation"); s.addEventListener("change", () => lookAfter(s.value)); }
  $("whose").replaceChildren(...(s ? [s] : []));
}

/** What concerns the box as a whole. */
async function boxCards() {
  const [backups, blocked, certs] = await Promise.all([api("GET", "/backups"), api("GET", "/blocked-addresses"), api("GET", "/certificates"), need("organisations")]);
  const cert = certs.items.find((c) => c.state === "ACTIVE" && c.purpose === "SERVER"), mine = D.organisations.find((o) => o.id === OWNER);
  const others = D.organisations.filter((o) => o.id !== OWNER);
  return [
    card("Backups", (backups.nightly ? `One is made every night, and the latest ${backups.nightly} are kept` : "None are made by themselves") + (backups.directory ? " in " + backups.directory : "") + ". Download one now and then: it helps you only if it is not on this box when this box breaks.",
      [opens("Upload", uploadBackup), opens("Back up now", backUp, "primary")], list(backups.items, backupRow, "No backups yet.")),
    card("Encrypted connections", !certs.in_use ? "Phones and browsers connect unencrypted. You can change that under Settings."
      : certs.own_files ? "Phones and browsers can connect encrypted, with the certificate you gave." : "Phones and browsers can connect encrypted. They warn about it until they have been given this file; open it on a computer to install it.",
      certs.in_use && !certs.own_files && button("Download the file", async () => { keep(await api("GET", "/certificates/authority"), "commos-authority.crt"); return "Downloaded"; }),
      certs.in_use && !certs.own_files && cert && row({ title: "Certificate for " + cert.names.join(", "), sub: "Good until " + new Date(cert.not_after).toLocaleDateString() + ", and renewed by itself before then", badges: badge("Active", "ok") })),
    card("Kept out", "Addresses on the internet that kept giving wrong passwords. They are let back in after an hour.", null, list(blocked.items, (b) => row({
      title: b.address, sub: "Since " + time(b.since) + " · " + Math.ceil(b.seconds_left / 60) + " more minutes" + (b.ignored ? " · tried " + b.ignored + " more times" : ""),
      acts: button("Let back in", () => api("DELETE", "/blocked-addresses/" + b.address).then(() => "Let back in")),
    }), "Nobody at the moment.")),
    card("Organisations", "Let others use this box as if it were their own.", opens("Add an organisation", () => editOrganisation(), "primary"), list([mine, ...others].filter(Boolean), (o) => row({
      title: o.name, sub: o.id === OWNER ? "This box's own" : (o.settings || {}).sip_domain || "",
      acts: [o.id !== OWNER && opens("Look after", () => lookAfter(o.id)), opens("Edit", () => editOrganisation(o)),
        o.id !== OWNER && removes("“" + o.name + "”", () => api("DELETE", "/organisations/" + o.id).then(whose))],
    }), "")),
  ];
}

async function systemTab() {
  const [info, events, log] = await Promise.all([api("GET", "/info"), api("GET", "/_introspect/events"), api("GET", "/audit?limit=100&cursor=newest"), need("extensions", "users", "automations")]);
  const [box, programs] = await Promise.all([org ? [] : boxCards(), programsCard()]);
  const up = (Date.now() - new Date(info.started_at)) / 60000;
  const cell = (k, v) => h("div", { cls: "infocell" }, h("div", { cls: "k" }, k), h("div", { cls: "v" }, v || "–"));
  return [
    card("This system", null, [h("a", { cls: "button", href: "#setup" }, "Find phones"), h("a", { cls: "button", href: "/metrics" }, "Metrics")],
      h("div", { cls: "infobar" }, cell("Version", info.version), cell("Running for", up > 2880 ? Math.floor(up / 1440) + " days" : up > 120 ? Math.floor(up / 60) + " hours" : Math.floor(up) + " minutes"), cell("Machine", info.arch + " / " + info.os), cell("Layout", info.topology), cell("Spec", info.spec_version))),
    card("Tell me when…", "Get an email, or tell another program, when something happens.", opens("Add an alert", () => editAlert(), "primary"), list(D.automations, alertRow, "No alerts yet. A good first one is an outside line that stops working.")),
    programs,
    box,
    card("Who changed what", "Every change and sign-in. Entries cannot be edited, and it shows if somebody has tampered with them.", button("Check it is complete", async () => {
      const c = await api("GET", "/audit/check");
      if (!c.intact) throw new Error("This record has been tampered with: " + (c.broken_at ? "an entry was changed or removed." : "the latest entries are missing."));
      return "Complete: all " + c.entries + " entries are as they were written";
    }), list(log.items, deedRow, "Nothing yet.")),
    card("For troubleshooting", null, null, h("details", { style: "padding:0 16px", open: opened, ontoggle: (ev) => (opened = ev.target.open) }, h("summary", null, "The latest events"),
      list([...events].reverse(), (e) => row({ title: e.type, sub: time(e.time) + " · " + (e.subject || "") }), "Nothing yet."))),
  ];
}
let opened = false;

__SETTINGS__
__SETUP__
// ---- the page --------------------------------------------------------------------------------

/** [address, title, what to show, seconds between refreshes] */
const TABS = [
  ["now", "Now", nowTab, 2],
  ["people", "People & phones", peopleTab, 15],
  ["answering", "Answering", answeringTab, 0],
  ["lines", "Outside lines", linesTab, 5],
  ["messages", "Messages", messagesTab, 0],
  ["settings", "Settings", settingsTab, 5],
  ["system", "System", systemTab, 5],
];
// Reached from elsewhere, and then belonging to that.
const SETUP_TAB = ["setup", "Find phones", setupTab, 0];
const ALLOW_TAB = ["allow", "Access", allowTab, 0];
const tab = () => [...TABS, SETUP_TAB, ALLOW_TAB].find(([id]) => "#" + id === location.hash.split("?")[0]) || TABS[0];
let drawn = 0;

const ICONS = {
  now: '<circle cx="5" cy="8" r="3"/><circle cx="19" cy="8" r="3"/><path d="M5 11c0 10 14 10 14 0"/>',
  people: '<circle cx="12" cy="8" r="4"/><path d="M4 21c0-9 16-9 16 0"/>',
  messages: '<path d="M3 6h18v13H3z"/><path d="M3 7l9 7 9-7"/>',
  more: '<path d="M4 7h16M4 12h16M4 17h16"/>',
};
function icon(name) {
  const n = h("span", { cls: "icon" });
  n.innerHTML = `<svg viewBox="0 0 24 24" aria-hidden="true">${ICONS[name]}</svg>`;
  return n;
}
/** The tabs at the top; on a narrow screen, the most used at the bottom, where a thumb is. */
function drawNav(at) {
  at = { setup: "people", allow: "system" }[at] || at;
  const unheard = (D.voicemails || []).filter((v) => !v.read).length, sig = at + unheard;
  if (drawNav.sig === sig) return;
  drawNav.sig = sig;
  const link = ([t, name], label, pic) => h("a", { href: "#" + t, cls: t === at ? "on" : null, "aria-current": t === at ? "page" : null }, pic && icon(t), label || name,
    t === "messages" && unheard > 0 && h("span", { cls: "count", "aria-label": unheard + " new" }, unheard));
  $("nav").replaceChildren(...TABS.map((t) => link(t)));
  const few = ["now", "people", "messages"], rest = TABS.filter(([t]) => !few.includes(t));
  $("foot").replaceChildren(...few.map((t) => link(TABS.find(([x]) => x === t), t === "people" && "People", true)),
    h("button", { type: "button", cls: rest.some(([t]) => t === at) ? "on" : null, onclick: () => {
      form("More", null, [h("div", { cls: "more" }, rest.map(([t, name]) => h("a", { href: "#" + t, cls: "button", onclick: () => $("dlg").close() }, name)))], null);
    } }, icon("more"), "More"));
}

async function show(quietly) {
  const [id, title, draw] = tab(), mine = ++drawn;
  drawNav(id);
  document.body.dataset.tab = id;
  document.title = title + " · CommOS";
  if (id !== "now") { live.kind = ""; $("say").textContent = title; $("desk").replaceChildren(); live.calls.clear(); if (live.pick) unpick(); }
  try {
    const page = await draw(quietly === true);
    if (mine !== drawn) return; // somewhere else by now
    const main = $("main"), nodes = [page].flat(9).filter(Boolean);
    // A page that looks after itself is left where it is.
    if (nodes.length !== main.childNodes.length || nodes.some((n, i) => main.childNodes[i] !== n)) {
      const keep = [...document.querySelectorAll(".scroll")].map((s) => s.scrollTop);
      main.replaceChildren(...nodes);
      document.querySelectorAll(".scroll").forEach((s, i) => (s.scrollTop = keep[i] || 0));
    }
    $("conn").hidden = true;
    drawNav(id);
    if (id === "system") whose().catch(() => {});
  } catch (e) {
    if (mine !== drawn) return;
    $("conn").hidden = false;
    if (!$("main").childElementCount) $("main").replaceChildren(h("div", { cls: "empty" }, e.message));
  }
}

let last = Date.now();
setInterval(() => {
  const [id, , , every] = tab();
  // Leave the page alone while somebody is using it. The switchboard changes only what has changed.
  const busy = document.hidden || $("dlg").open || (id !== "now" && $("main").contains(document.activeElement)) || document.querySelector("audio");
  if (every && !busy && Date.now() - last >= every * 1000) { last = Date.now(); show(true); }
}, 500);
addEventListener("hashchange", () => { $("main").replaceChildren(); show(); scrollTo(0, 0); });
whose().catch(() => {}).then(show);

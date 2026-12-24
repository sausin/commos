// The switchboard: calls as cords on the panel at the top, and under it a key for every phone. Only what
// has changed is touched, so that nothing moves under the pointer and hundreds of keys cost nothing.

const SLOW = [...PLACES, "routes", "carriers", "gateways", "lineStatus", "registrations", "voicemails"];
const live = { at: 0, keys: new Map(), calls: new Map(), node: null, past: "", kind: "", find: "", only: false, pick: null };
const readySaid = (n) => (n === 1 ? "1 phone" : n + " phones");
const COUNT = ["No", "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Nine", "Ten"];
const countOf = (n) => COUNT[n] || String(n);
const nameOf = (n) => { const e = D.extensions.find((x) => x.number === n); return whoAt(e) || n; };
const isOurs = (n) => D.extensions.some((x) => x.number === n);
const ago = (v) => Date.now() - new Date(v);

/** Who is on a call at this moment. Its record says who it began with; the exchange knows who is there now. */
function parties(c) {
  const t = D.lamps.talking.find((x) => x.call_id === c.id), parked = D.parked.find((p) => p.call_id === c.id);
  const side = (n, ref) => ({ number: n, name: n ? nameOf(n) : where(ref), ours: isOurs(n), ref: n && isOurs(n) ? "sip:" + n : ref });
  const plain = (ref) => /^(sip|tel|external):/i.test(ref) || !ref.includes(":") ? user(ref) : "";
  const a = side(t ? t.caller : plain(c.from_ref), c.from_ref), b = side(t ? t.callee : plain(c.to_ref), c.to_ref), more = (t && t.others) || [];
  if (parked) return { a: side(parked.caller, "sip:" + parked.caller), parked };
  const at = D.lamps.items.filter((l) => l.calls.includes(c.id)).map((l) => l.number);
  if (more.length) return { a, b: { ...b, name: [[b.name, ...more.slice(0, -1).map(nameOf)].join(", "), nameOf(more[more.length - 1])].join(" and "), also: 2 + more.length + " people" }, more: true };
  if (c.state !== "ANSWERED" && c.state !== "HELD" && at.length && !at.includes(b.number)) b.also = "ringing at " + (at.length > 3 ? at.length + " phones" : at.map(nameOf).join(", "));
  else if (t && user(c.to_ref) !== b.number && /^(ringgroup|queue|ivr|callflow):/.test(c.to_ref)) b.also = "for " + where(c.to_ref);
  return { a, b };
}

/** [class, lamp, word, since when] of a call. */
function callIs(c, parked) {
  if (parked) return ["parked", "purple", "Parked", parked.since];
  if (c.state === "ANSWERED") return ["", "ok", "Talking", c.answered_at];
  if (c.state === "HELD") return ["held", "purple", "On hold", c.answered_at];
  return ["ringing", c.state === "RINGING" ? "warn" : "info", c.state === "RINGING" ? "Ringing" : "Connecting", c.created_at];
}
// The same cord lying across, and for narrow screens hanging down.
const ACROSS = { "": "M0,12 Q50,17 100,12", ringing: "M0,12 Q46,16 91,12", held: "M0,12 C28,31 72,31 100,12", parked: "M0,12 Q30,14 62,12 L62,26" };
const DOWN = { "": "M8,0 Q10,50 8,100", ringing: "M8,0 L8,84", held: "M8,0 C-5,30 -5,70 8,100", parked: "M8,0 L8,62" };
function cord([kind, lamp, word, since], parked) {
  const n = h("div", { cls: "cord " + kind });
  // Nothing here comes from outside.
  n.innerHTML = `<svg class="across" viewBox="0 0 100 28" preserveAspectRatio="none" aria-hidden="true"><path d="${ACROSS[kind]}"/></svg><svg class="down" viewBox="0 0 16 100" preserveAspectRatio="none" aria-hidden="true"><path d="${DOWN[kind]}"/></svg>`;
  n.append(h("span", { cls: "jack in a" }), !parked && h("span", { cls: "jack b" + (kind === "ringing" ? "" : " in") }) || "",
    h("div", { cls: "says" }, h("span", { cls: "lamp " + lamp }), word, h("span", { "data-since": since }, duration(ago(since)))));
  return n;
}

function callRow(c, p, is) {
  const end = (s, cls) => h("div", { cls: "end " + cls }, h("div", { cls: "who" }, s.name), h("div", { cls: "small" }, [!p.more && s.name !== s.number && s.number, s.also].filter(Boolean).join(" · ")));
  const says = p.b ? p.a.name + " and " + p.b.name : p.a.name;
  const act = (id, label, f) => { const b = button(label, f); b.dataset.act = id; b.setAttribute("aria-label", label + ": " + says); return b; };
  // Asks again on the button itself: nothing to aim for elsewhere, and no call ended by a slip.
  const hang = h("button", { type: "button", "data-act": "hang", "aria-label": "Hang up: " + says, onclick: async () => {
    if (!hang.sure) {
      hang.sure = setTimeout(() => { hang.sure = 0; hang.textContent = "Hang up"; hang.className = ""; hang.setAttribute("aria-label", "Hang up: " + says); }, 4000);
      hang.textContent = "Really?"; hang.className = "primary"; hang.setAttribute("aria-label", "Press again to end the call of " + says);
      return;
    }
    clearTimeout(hang.sure); hang.disabled = true;
    try { await api("POST", `/calls/${c.id}/hangup`, {}); toast("Hung up"); show(true); } catch (e) { toast(e.message, true); hang.disabled = false; }
  } }, "Hang up");
  return h("div", { cls: "call " + is[0], role: "group", "aria-label": says + ", " + is[2].toLowerCase() },
    end(p.a, "a"), cord(is, p.parked), p.b ? end(p.b, "b") : h("div", { cls: "end b" }, h("div", { cls: "who place" }, p.parked.code), h("div", { cls: "small" }, "Dial this on any phone to take the call")),
    h("div", { cls: "acts" },
      !p.parked && !p.more && c.state === "ANSWERED" && act("hold", "Hold", () => api("POST", `/calls/${c.id}/hold`, {}).then(() => "On hold")),
      c.state === "HELD" && !p.parked && !p.more && act("hold", "Resume", () => api("POST", `/calls/${c.id}/resume`, {}).then(() => "Resumed")),
      !p.parked && !p.more && ["ANSWERED", "HELD"].includes(c.state) && act("park", "Park", () => park(c)),
      !p.parked && ["ANSWERED", "HELD"].includes(c.state) && h("button", { type: "button", "data-act": "add", "aria-label": "Add somebody: " + says, onclick: () => pickFor(c, p, true) }, "Add"),
      !p.more && (p.parked || ["ANSWERED", "HELD"].includes(c.state)) && h("button", { type: "button", "data-act": "move", "aria-label": "Transfer: " + says, onclick: () => pickFor(c, p) }, "Transfer"), hang));
}

function drawDesk(calls) {
  const desk = $("desk"), now = new Map(), had = desk.contains(document.activeElement) && document.activeElement.dataset.act, hadRow = had && document.activeElement.closest(".call");
  for (const c of calls) {
    const p = parties(c), is = callIs(c, p.parked), sig = JSON.stringify([p, is]), was = live.calls.get(c.id);
    now.set(c.id, was && was.sig === sig ? was : { sig, node: callRow(c, p, is) });
    if (hadRow && was && was.node === hadRow && was !== now.get(c.id)) setTimeout(() => (now.get(c.id).node.querySelector(`[data-act=${had}]`) || now.get(c.id).node.querySelector("button")).focus());
  }
  live.calls = now;
  const nodes = [...now.values()].map((x) => x.node);
  if (nodes.length !== desk.children.length || nodes.some((n, i) => desk.children[i] !== n)) desk.replaceChildren(...nodes);
}

/** The one sentence that says how things are, and what kind of sentence it is. */
function headline(calls, phones, missing) {
  if (!D.extensions.length) return ["new", "No phones yet. ", h("a", { href: "#setup" }, "Find the phones on your network"), "."];
  const down = D.carriers.map((c) => [c, lineState(c)]).find(([, st]) => st[2]);
  if (down) return ["line " + down[0].id, "“" + down[0].name + "” is down. ", h("a", { href: "#lines" }, "See why"), ". Calls between your phones still work."];
  const all_ = calls.map((c) => ({ c, ...parties(c) })), ringing = all_.filter((x) => !x.parked && x.c.state === "RINGING");
  const long = ringing.find((x) => ago(x.c.created_at) > 20000);
  if (long) return ["long " + long.c.id, long.b.name + " has been ringing for " + Math.floor(ago(long.c.created_at) / 10000) * 10 + " seconds."];
  const off = missing.length > 0 && [" ", h("button", { type: "button", cls: "link", onclick: () => { live.only = !live.only; drawBoard(); board().scrollIntoView({ block: "start" }); } }, missing.length === 1 ? nameOf(missing[0].number) + " is offline" : missing.length + " phones are offline"), "."];
  if (all_.length === 1) {
    const { c, a, b, parked } = all_[0];
    const s = parked ? a.name + " is waiting to be picked up." : c.state === "HELD" ? a.name + " and " + b.name + " are on hold." : c.state === "ANSWERED" ? a.name + " is talking to " + b.name + "." : a.name + " is calling " + b.name + ".";
    return ["one " + c.id + c.state + !!parked, s];
  }
  if (all_.length) {
    const parked = all_.filter((x) => x.parked).length, held = all_.filter((x) => !x.parked && x.c.state === "HELD").length;
    const also = ringing.length ? ringing.length === 1 ? "one ringing" : countOf(ringing.length).toLowerCase() + " ringing" : parked ? countOf(parked).toLowerCase() + " parked" : held ? countOf(held).toLowerCase() + " on hold" : "";
    return ["many " + all_.length + also, countOf(all_.length) + " calls" + (also ? ", " + also : "") + "."];
  }
  if (missing.length === phones.length && phones.length) return ["none", phones.length === 1 ? "Your phone is not connected yet." : "None of your " + readySaid(phones.length) + " is connected yet."];
  return ["quiet " + missing.length, "All quiet." + (missing.length ? "" : " " + readySaid(phones.length) + " ready."), off];
}
function drawHeadline(...about) {
  const [kind, ...words] = headline(...about);
  const said = words.flat().map((w) => (w && w.textContent) || w || "").join("").trim();
  if (kind !== live.kind) $("tell").textContent = said; // read out only when there is something new
  if (kind !== live.kind || $("say").textContent.trim() !== said) $("say").replaceChildren(...words.flat().filter(Boolean));
  live.kind = kind;
}

// --- the board ---

const board = () => live.node.querySelector(".board");
const ownPhone = (e) => user(routeOf(e)) === e.number;
/** What there is a key for: every phone, then the groups and queues. */
function boardKeys() {
  const online = new Set(D.registrations.map((r) => user(r.aor))), lit = new Map(D.lamps.items.map((l) => [l.number, l.state]));
  const calling = new Set(D.calls.filter((c) => ["INITIATED", "RINGING"].includes(c.state)).map((c) => user(c.from_ref)));
  const phones = D.extensions.filter(ownPhone).sort((a, b) => a.number.localeCompare(b.number, undefined, { numeric: true })).map((e) => {
    const s = lit.get(e.number);
    const is = s === "RINGING" ? ["warn", "Ringing", "lit rings"] : s || calling.has(e.number) ? calling.has(e.number) ? ["info", "Calling", "lit"] : ["ok", "Talking", "lit"]
      : !online.has(e.number) ? ["grey", "Offline", "off"] : e.do_not_disturb ? ["purple", "Do not disturb", "dnd"] : ["free", "Free", ""];
    return { id: e.number, number: e.number, name: whoAt(e), ref: "sip:" + e.number, is, e };
  });
  const places = [["groups", "ringgroup:", "Group"], ["queues", "queue:", "Queue"]].flatMap(([l, p, word]) => D[l].map((x) => ({ id: p + x.id, number: dialled(p + x.id) || "", name: named(x, word), ref: p + x.id, is: ["", word, "place"] })));
  return [...phones, ...places];
}
function keyNode(k) {
  const n = h("button", { type: "button", onclick: () => pressKey(live.keys.get(k.id).k) });
  return n;
}
function drawKey(n, k) {
  n.className = "key " + k.is[2];
  n.title = k.name;
  n.setAttribute("aria-label", [k.number, k.name, k.is[1]].filter(Boolean).join(", "));
  n.replaceChildren(...[k.is[0] && h("span", { cls: "lamp " + k.is[0] }), h("b", null, k.number || k.name), h("span", { cls: "name" }, k.number ? k.name : ""), h("span", { cls: "word" }, k.is[1])].filter(Boolean));
}
function drawBoard() {
  const all_ = boardKeys(), now = new Map(), want = live.find.toLowerCase();
  for (const k of all_) {
    const sig = [k.number, k.name, ...k.is].join("|"), was = live.keys.get(k.id), n = was ? was.node : keyNode(k);
    if (!was || was.sig !== sig) drawKey(n, k);
    const hide = (want && !(k.number + " " + k.name).toLowerCase().includes(want)) || (live.only && k.is[2] !== "off");
    if (n.hidden !== hide) n.hidden = hide;
    const no = !!live.pick && !(live.pick.adding ? ["free"] : ["free", "", "purple"]).includes(k.is[0]) || !!live.pick && live.pick.has.includes(k.number);
    if (n.disabled !== no) n.disabled = no;
    now.set(k.id, { sig, node: n, k });
  }
  const phones = all_.filter((k) => k.e).length, size = phones > 120 ? "dense" : phones > 24 ? "compact" : "full", b = board();
  const order = [...now.keys()].join() + size;
  live.keys = now;
  if (b.order !== order) {
    b.order = order; b.className = "board " + size;
    // So many are found by their hundred.
    const parts = new Map();
    for (const { node, k } of now.values()) {
      const part = !k.e ? "Groups and queues" : size === "dense" ? k.number.length > 2 ? k.number.slice(0, -2) + "00" : "0" : "";
      if (!parts.has(part)) parts.set(part, []);
      parts.get(part).push(node);
    }
    b.replaceChildren(...[...parts].map(([t, nodes]) => h("div", { cls: "part", role: "group", "aria-label": t || "Phones" }, t && h("h3", null, t), h("div", { cls: "keys" }, nodes))));
  }
  for (const part of b.children) part.hidden = [...part.lastChild.children].every((n) => n.hidden);
  b.classList.toggle("picking", !!live.pick);
  const none = live.node.querySelector(".none"), shown = [...now.values()].some((x) => !x.node.hidden);
  none.hidden = shown; none.textContent = !all_.length ? "Each phone gets a key here once it is set up." : live.only ? "Every phone is connected." : "Nobody matches.";
  live.node.querySelector(".only").hidden = !live.only;
}

/** The phone on this desk, which rings first when a call is placed from here. */
const myPhone = () => { const n = localStorage.getItem("my-phone"); return isOurs(n) ? n : (D.extensions.filter(ownPhone).find((e) => D.registrations.some((r) => user(r.aor) === e.number)) || {}).number; };

function pressKey(k) {
  if (live.pick) return putThrough(k.ref, k.name || k.number);
  if (!k.e) return placeCall(null, k.ref);
  const theirs = D.calls.filter((c) => DONE[c.state] && [c.from_ref, c.to_ref].some((r) => user(r) === k.number)).slice(0, 5);
  const others = D.extensions.filter((e) => ownPhone(e) && e.number !== k.number), mine = choice(myPhone() === k.number ? null : myPhone(), others.map((e) => [e.number, extName(e.number)]));
  const go = (label, act) => h("button", { type: "button", onclick: () => { $("dlg").close(); act(); } }, label);
  form(k.name || "Extension " + k.number, null, [
    h("p", { cls: "badge" }, h("span", { cls: "lamp " + k.is[0] }), k.number + " · " + k.is[1]),
    others.length > 0 && field("Call from", mine, "That phone rings first. When it is picked up, it calls " + (k.name || k.number) + "."),
    h("div", { cls: "line wrap" }, k.e.occupant ? go("Check out", () => checkOut(k.e)) : go("Check in", () => checkIn(k.e)), go("Edit", () => editExtension(k.e)), go("Forward", () => editForwarding(k.e)), go("Connect", () => showLogin(k.e).catch((e) => toast(e.message, true)))),
    theirs.length > 0 && [h("h4", null, "Latest calls"), theirs.map(pastRow)],
  ], others.length ? async () => {
    localStorage.setItem("my-phone", mine.value);
    await api("POST", "/calls", { direction: "INTERNAL", from_ref: "sip:" + mine.value, to_ref: k.ref });
    return "Ringing " + extName(mine.value);
  } : null, "Call");
}

/** Transferring, or adding somebody: the board turns into the list of whom to. */
function pickFor(c, p, adding) {
  const sides = p.b ? [p.a, p.b] : [p.a];
  // Somebody from outside stays; between two of ours, the one who called.
  const stay = Math.max(0, sides.length > 1 && sides[0].ours && !sides[1].ours ? 1 : 0);
  live.pick = { c, sides, stay, adding, has: sides.map((s) => s.number) };
  live.find = ""; live.only = false;
  drawPick(); drawBoard();
  board().parentNode.scrollIntoView({ block: "start" });
  live.node.querySelector(".search").focus({ preventScroll: true });
}
function drawPick() {
  const bar = live.node.querySelector(".pick"), p = live.pick;
  live.node.querySelector(".search").value = live.find;
  live.node.querySelector(".boardhead h2").hidden = !!p;
  bar.hidden = !p;
  if (!p) return bar.replaceChildren();
  if (p.adding) return bar.replaceChildren(h("h2", null, "Who joins " + p.sides.map((s) => s.name).join(" and ") + "?"), opens("Somebody outside", () => { const { c } = p; unpick(); addOutside(c); }), opens("Cancel", unpick));
  const who = choice(p.stay, p.sides.map((s, i) => [i, s.name]));
  who.setAttribute("aria-label", "Who is put through");
  who.onchange = () => (p.stay = Number(who.value));
  bar.replaceChildren(h("h2", null, "Put ", p.sides.length > 1 ? who : p.sides[0].name, " through to…"),
    opens("Somewhere else", () => { const { c } = p; unpick(); transferCall(c); }), opens("Cancel", unpick));
}
function unpick() { live.pick = null; live.find = ""; drawPick(); drawBoard(); }
addEventListener("keydown", (e) => { if (e.key === "Escape" && live.pick && !$("dlg").open) unpick(); });
async function putThrough(ref, name) {
  const { c, sides, stay, adding } = live.pick, leaves = sides[1 - stay];
  unpick();
  try {
    if (adding) {
      await api("POST", `/calls/${c.id}/add`, { to_ref: ref });
      toast("Ringing " + name + ". They join when they answer.");
      return show(true);
    }
    await api("POST", `/calls/${c.id}/transfer`, { to_ref: ref, ...(leaves && { from_ref: leaves.ref }) });
    toast(sides[stay].name + " is put through to " + name);
  } catch (e) { toast(e.message, true); }
  show(true);
}

function addOutside(c) {
  const n = text("", { type: "tel", required: true, placeholder: "+44 20 7946 0000" });
  form("Add somebody outside", "They are called, and join when they answer.", [field("Number", n)], async () => {
    await api("POST", `/calls/${c.id}/add`, { to_ref: "external:" + n.value.replace(/[^\d+*#]/g, "") });
    return "Ringing " + n.value;
  }, "Call");
}

// --- what was ---

/** Nobody picked up, whether or not the caller then left a message. */
const unanswered = (c) => ["NO_ANSWER", "BUSY", "REJECTED"].includes(c.state) || (c.state === "ENDED" && !c.answered_by && !c.quality && isOurs(user(c.to_ref)) && /^sip:/i.test(c.to_ref));
const heardOf = () => JSON.parse(localStorage.getItem("missed-done") || "[]");
/** Calls from the last day that nobody has answered or got back to, one for each pair. */
function missedCalls(past) {
  const done = new Set(heardOf()), seen = new Map(), over = new Set();
  for (const c of past) { // the latest first
    const pair = user(c.from_ref) + ">" + user(c.to_ref), back = user(c.to_ref) + ">" + user(c.from_ref);
    if (ago(c.created_at) > 86400000) break;
    if (c.answered_by || c.quality) { over.add(pair).add(back); continue; }
    if (!unanswered(c) || c.hangup_cause === "POLICY" || over.has(pair) || done.has(c.id) || !/^(sip|tel|external):/i.test(c.to_ref) || !/\d/.test(user(c.from_ref)) || user(c.to_ref).startsWith("*") || c.direction === "OUTBOUND") continue;
    if (seen.has(pair)) seen.get(pair).push(c); else seen.set(pair, [c]);
  }
  return [...seen.values()];
}
const tel = (ref) => (isOurs(user(ref)) ? "sip:" : "external:") + user(ref);
function slip(cs) {
  const c = cs[0], to = user(c.to_ref);
  return h("div", { cls: "slip" }, h("div", { cls: "main" }, h("div", { cls: "t" }, where(c.from_ref, c.created_at)),
    h("div", { cls: "s" }, ({ BUSY: "Line was busy: ", REJECTED: "Declined by " }[c.state] || "Not answered by ") + extName(to) + " · " + time(c.created_at) + (cs.length > 1 ? " · tried " + cs.length + " times" : ""))),
    h("div", { cls: "acts" }, opens("Call back", () => placeCall(isOurs(to) ? to : null, tel(c.from_ref))),
      opens("Done", () => { localStorage.setItem("missed-done", JSON.stringify([...cs.map((x) => x.id), ...heardOf()].slice(0, 300))); drawPast(true); })));
}
function pastRow(c) {
  const talked = c.answered_at && c.ended_at && duration(new Date(c.ended_at) - new Date(c.answered_at));
  return h("div", { cls: "row past" }, h("time", null, time(c.created_at)), h("div", { cls: "main" }, h("div", { cls: "t" }, callTitle(c)), c.answered_by && isOurs(c.answered_by) && !["sip:", "tel:"].some((p) => c.to_ref.startsWith(p + c.answered_by)) && h("div", { cls: "s" }, extName(c.answered_by, c.created_at) + " answered"), WHY[c.hangup_cause] && h("div", { cls: "s" }, WHY[c.hangup_cause])),
    c.quality && c.quality.mos < 3.1 && h("span", { title: c.quality.packet_loss + "% of the sound was lost on the network" }, badge("Poor sound", "warn")),
    c.state === "ENDED" ? unanswered(c) ? badge("Not answered", "warn") : h("span", { cls: "len" }, talked || "Ended") : badge(...DONE[c.state]));
}
function drawPast(now) {
  const past = D.calls.filter((c) => DONE[c.state]), missed = missedCalls(past), box = live.node.querySelector(".lists");
  const sig = past.map((c) => c.id + c.state + !!c.quality).join() + "|" + missed.length + D.extensions.map((e) => whoAt(e)).join();
  if (!now && (sig === live.past || box.contains(document.activeElement))) return;
  live.past = sig;
  box.replaceChildren(
    card("Missed calls", null, null, missed.length ? h("div", { cls: "slips" }, missed.slice(0, 12).map(slip)) : h("div", { cls: "empty" }, "Nobody is waiting for a call back.")),
    card("Recent calls", null, opens("Download", downloadCalls), list(past.slice(0, 40), pastRow, "No calls yet.")));
}

async function nowTab(quietly) {
  // What changes by the second, and what only somebody changes.
  const slow = !quietly || Date.now() - live.at > 15000;
  await Promise.all([need("calls", "parked"), api("GET", "/lamps").then((l) => (D.lamps = l)), slow && need(...SLOW)]);
  if (slow) live.at = Date.now();
  if (tab()[0] !== "now") return [];
  if (!live.node || live.org !== org) {
    Object.assign(live, { org, keys: new Map(), calls: new Map(), past: "", kind: "", pick: null });
    live.node = h("div", null, h("div", { cls: "rooms" }),
      h("section", null, h("div", { cls: "boardhead" }, h("h2", null, "Phones"), h("div", { cls: "pick", hidden: true }), opens("Show all", () => { live.only = false; drawBoard(); }, "only"),
        h("input", { cls: "search", type: "search", placeholder: "Name or number", "aria-label": "Find a phone", oninput: (ev) => { live.find = ev.target.value; drawBoard(); },
          onkeydown: (ev) => { const first = ev.key === "Enter" && live.find && [...live.keys.values()].find((x) => !x.node.hidden && !x.node.disabled); if (first) first.node.click(); } }),
        opens("Place a call", () => placeCall(), "primary")),
      h("div", { cls: "board" }), h("div", { cls: "empty none", hidden: true })),
      h("div", { cls: "two lists" }));
  }
  const calls = D.calls.filter((c) => LIVE[c.state]).reverse(), online = new Set(D.registrations.map((r) => user(r.aor)));
  if (live.pick && !calls.some((c) => c.id === live.pick.c.id)) { toast("That call has ended"); unpick(); }
  const phones = D.extensions.filter(ownPhone);
  drawHeadline(calls, phones, phones.filter((e) => !online.has(e.number)));
  // Before there is a phone there is one thing to do, and it is said above.
  live.node.querySelector(".boardhead").hidden = live.node.querySelector(".lists").hidden = !D.extensions.length;
  drawDesk(calls); drawBoard(); drawPast();
  const rooms = await Promise.all(D.rooms.filter((r) => r.participants.length).map(async (r) => [r, await all(`/conferences/${r.id}/participants`)]));
  live.node.querySelector(".rooms").replaceChildren(...rooms.filter(([, p]) => p.length).map(([r, p]) => roomNow(r, p)));
  return live.node;
}
setInterval(() => { for (const n of $("desk").querySelectorAll("[data-since]")) n.textContent = duration(ago(n.dataset.since)); }, 1000);

"use strict";
// A SIP phone in a page: signalling over a WebSocket (RFC 7118), audio over WebRTC.
const HTTPS_PORT = __HTTPS_PORT__;
const $ = (id) => document.getElementById(id);
const show = (id, on) => { $(id).hidden = !on; };
const random = (n = 8) => [...crypto.getRandomValues(new Uint8Array(n))].map((b) => b.toString(16).padStart(2, "0")).join("");

const saved = {
  get(key, otherwise) { try { return JSON.parse(localStorage.getItem("commos-phone-" + key)) ?? otherwise; } catch { return otherwise; } },
  set(key, value) { try { localStorage.setItem("commos-phone-" + key, JSON.stringify(value)); } catch { /* private browsing */ } },
};

// --- MD5, which SIP passwords are checked with and browsers do not offer ---
function md5(text) {
  const bytes = new TextEncoder().encode(text), n = bytes.length;
  const words = new Uint32Array((((n + 8) >> 6) + 1) * 16);
  bytes.forEach((b, i) => { words[i >> 2] |= b << (8 * (i % 4)); });
  words[n >> 2] |= 0x80 << (8 * (n % 4));
  words[words.length - 2] = n * 8;
  const turn = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];
  const sum = new Uint32Array([0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476]);
  for (let at = 0; at < words.length; at += 16) {
    let [a, b, c, d] = sum;
    for (let i = 0; i < 64; i++) {
      const round = i >> 4;
      const f = [(b & c) | (~b & d), (d & b) | (~d & c), b ^ c ^ d, c ^ (b | ~d)][round];
      const k = [i, 5 * i + 1, 3 * i + 5, 7 * i][round] % 16;
      const x = (a + f + Math.floor(Math.abs(Math.sin(i + 1)) * 2 ** 32) + words[at + k]) | 0;
      const s = turn[round][i % 4];
      [a, d, c, b] = [d, c, b, (b + ((x << s) | (x >>> (32 - s)))) | 0];
    }
    sum[0] += a; sum[1] += b; sum[2] += c; sum[3] += d;
  }
  return [...new Uint8Array(sum.buffer)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

// --- SIP messages ---
function parse(raw) {
  const split = raw.indexOf("\r\n\r\n");
  const lines = (split < 0 ? raw : raw.slice(0, split)).replace(/\r\n[ \t]+/g, " ").split("\r\n");
  const first = lines.shift();
  const headers = lines.map((l) => { const i = l.indexOf(":"); return [l.slice(0, i).trim().toLowerCase(), l.slice(i + 1).trim()]; });
  const all = (name) => headers.filter(([n]) => n === name.toLowerCase()).map(([, v]) => v);
  const response = /^SIP\/2\.0 (\d+) ?(.*)/.exec(first);
  return {
    status: response ? +response[1] : 0, reason: response?.[2], method: response ? null : first.split(" ")[0],
    all, get: (name) => all(name)[0] ?? "", body: split < 0 ? "" : raw.slice(split + 4),
  };
}
const uriOf = (header) => /<([^>]+)>/.exec(header)?.[1] ?? header.split(";")[0].trim();
const tagOf = (header) => /;\s*tag=([^;>\s]+)/i.exec(header)?.[1] ?? "";
const numberOf = (header) => { const u = /^sips?:([^@;>]+)@/i.exec(uriOf(header))?.[1] ?? ""; try { return decodeURIComponent(u); } catch { return u; } };
const nameOf = (header) => (/^\s*"((?:[^"\\]|\\.)*)"/.exec(header)?.[1] ?? /^\s*([^<"]+)</.exec(header)?.[1] ?? "").replace(/\\(.)/g, "$1").trim();
const userPart = (number) => encodeURIComponent(number).replace(/%2B/g, "+");

// --- the line ---
let account = null;      // { number, password, domain, name }
let socket = null, retry = 0, renewing = 0, challenge = null, registered = false;
const waiting = new Map(); // branch → what to do with a response
const here = random(6) + ".invalid", device = saved.get("device") || random(6);
saved.set("device", device);

const contact = () => `<sip:${device}@${here};transport=ws>`;
const aor = () => `sip:${userPart(account.number)}@${account.domain}`;

function status(kind, text) {
  $("dot").className = "dot " + kind;
  $("line").textContent = text;
  $("callbutton").disabled = $("voicemail").disabled = kind !== "live";
}
function complain(text) { $("notice").textContent = text || ""; show("notice", !!text); }

function connect() {
  clearTimeout(retry);
  const ws = socket = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/sip`, "sip");
  status("", "Connecting…");
  ws.onopen = register;
  ws.onmessage = async (e) => received(parse(typeof e.data === "string" ? e.data : await e.data.text()));
  ws.onclose = () => {
    if (ws !== socket) return;
    registered = false;
    waiting.clear();
    clearTimeout(renewing);
    if (!account) return;
    status("down", "Not connected; trying again");
    retry = setTimeout(connect, 3000);
  };
}

function send(first, headers, body) {
  if (socket?.readyState !== WebSocket.OPEN) return false;
  const lines = headers.filter(([, v]) => v !== undefined && v !== "").map(([n, v]) => `${n}: ${v}`);
  if (body) lines.push("Content-Type: application/sdp");
  lines.push("Content-Length: " + new TextEncoder().encode(body || "").length);
  socket.send(`${first}\r\n${lines.join("\r\n")}\r\n\r\n${body || ""}`);
  return true;
}

function authorization(method, uri) {
  if (!challenge || !account) return undefined;
  const { realm, nonce } = challenge, nc = (++challenge.uses).toString(16).padStart(8, "0"), cnonce = random(4);
  const secret = md5(`${account.number}:${realm}:${account.password}`);
  const response = md5(`${secret}:${nonce}:${nc}:${cnonce}:auth:${md5(`${method}:${uri}`)}`);
  return `Digest username="${account.number}", realm="${realm}", nonce="${nonce}", uri="${uri}", response="${response}", algorithm=MD5, qop=auth, nc=${nc}, cnonce="${cnonce}"`;
}

/** Send a request; `heard` gets every response to it. A demand for the password is met here. */
function request(method, uri, d, extra, body, heard) {
  const attempt = (again) => {
    const cseq = d.cseq = (d.cseq || 0) + 1, branch = d.branch = "z9hG4bK" + random();
    waiting.set(branch, (r) => {
      if (r.status >= 200) waiting.delete(branch);
      const asked = r.status === 401 && /realm="([^"]*)".*nonce="([^"]*)"/.exec(r.get("WWW-Authenticate"));
      if (asked) challenge = { realm: asked[1], nonce: asked[2], uses: 0 };
      if (r.status >= 300 && method === "INVITE") acknowledge(d, r, uri, cseq, branch);
      if (asked && !again && !d.over) attempt(true); else heard?.(r);
    });
    const sent = send(`${method} ${uri} SIP/2.0`, [
      ["Via", `SIP/2.0/${location.protocol === "https:" ? "WSS" : "WS"} ${here};branch=${branch}`], ["Max-Forwards", "70"],
      ["From", d.local], ["To", d.remote], ["Call-ID", d.id], ["CSeq", `${cseq} ${method}`], ["Contact", contact()],
      ["User-Agent", "CommOS web phone"], ["Authorization", authorization(method, uri)], ...(extra || []),
    ], body);
    if (!sent) { waiting.delete(branch); heard?.({ status: 503, get: () => "", body: "" }); }
    return cseq;
  };
  return attempt(false);
}

function acknowledge(d, r, uri, cseq, branch) {
  send(`ACK ${uri} SIP/2.0`, [
    ["Via", `SIP/2.0/${location.protocol === "https:" ? "WSS" : "WS"} ${here};branch=${branch}`], ["Max-Forwards", "70"],
    ["From", d.local], ["To", r.get("To")], ["Call-ID", d.id], ["CSeq", `${cseq} ACK`],
  ]);
}

function respond(m, code, reason, extra, body, tag) {
  const to = m.get("To") + (tagOf(m.get("To")) || code === 100 ? "" : `;tag=${tag || random(4)}`);
  send(`SIP/2.0 ${code} ${reason}`, [
    ...m.all("Via").map((v) => ["Via", v]), ["From", m.get("From")], ["To", to], ["Call-ID", m.get("Call-ID")],
    ["CSeq", m.get("CSeq")], ["Contact", contact()], ...(extra || []),
  ], body);
}

const registration = { id: random() };
function register(expires = 120) {
  if (typeof expires !== "number") expires = 120; // called by an event
  clearTimeout(renewing);
  registration.local = `<${aor()}>;tag=${random(4)}`;
  registration.remote = `<${aor()}>`;
  request("REGISTER", `sip:${account.domain}`, registration, [["Expires", String(expires)]], null, (r) => {
    if (!expires || !account) return;
    if (r.status === 200) {
      registered = true;
      complain(microphone() ? "" : NO_MICROPHONE);
      status("live", "Ready");
      saved.set("account", account);
      renewing = setTimeout(register, 60000);
    } else if (r.status === 401 || r.status === 403) {
      signOut();
      complain("That extension and password do not match.");
    } else {
      status("down", "The phone system is not answering");
      renewing = setTimeout(register, 10000);
    }
  });
}

function received(m) {
  if (m.status) return waiting.get(/branch=([^;,\s]+)/.exec(m.get("Via"))?.[1])?.(m);
  const ours = call && call.id === m.get("Call-ID");
  switch (m.method) {
    case "INVITE": return ours ? renegotiate(m) : ringing(m);
    case "ACK": return;
    case "CANCEL":
      respond(m, 200, "OK");
      if (ours && call.state === "incoming") {
        respond(call.invite, 487, "Request Terminated", [], null, call.tag);
        finish("Missed", true);
      }
      return;
    case "BYE":
      respond(m, ours ? 200 : 481, ours ? "OK" : "No Such Call");
      if (ours) finish("Call ended");
      return;
    case "NOTIFY": {
      respond(m, 200, "OK");
      const waits = /Voice-Message:\s*(\d+)/i.exec(m.body);
      if (waits) $("voicemail").textContent = +waits[1] ? `Voicemail (${waits[1]} new)` : "Voicemail";
      return;
    }
    case "OPTIONS": case "INFO": return respond(m, 200, "OK");
    default: return respond(m, 501, "Not Implemented");
  }
}

// --- settings, of this browser ---
const RECOMMENDED = { mic: "", speaker: "", ringer: "", volume: 1, clean: true, intercom: true };
let prefs = { ...RECOMMENDED, ...saved.get("prefs", {}) };
/** Open the chosen microphone or, if it has been unplugged, whichever there is. */
async function listen() {
  const how = { echoCancellation: prefs.clean, noiseSuppression: prefs.clean, autoGainControl: prefs.clean };
  const open = (more) => navigator.mediaDevices.getUserMedia({ audio: { ...how, ...more } });
  if (!prefs.mic) return open();
  try { return await open({ deviceId: { exact: prefs.mic } }); }
  catch (e) { if (!["OverconstrainedError", "NotFoundError"].includes(e.name)) throw e; }
  return open();
}
/** Play through the chosen speaker, or the computer's if that is gone. */
const through = (player, id) => player?.setSinkId?.(id).catch(() => player.setSinkId("").catch(() => {}));

async function openSettings() {
  settingsOpen = true;
  paint();
  let all = [];
  if (microphone()) {
    all = await navigator.mediaDevices.enumerateDevices().catch(() => []);
    // Devices have no names until the microphone has been allowed.
    if (all.some((d) => d.kind === "audioinput" && !d.label)) {
      const s = await navigator.mediaDevices.getUserMedia({ audio: true }).catch(() => null);
      s?.getTracks().forEach((t) => t.stop());
      all = await navigator.mediaDevices.enumerateDevices().catch(() => all);
    }
  }
  for (const [id, kind] of [["mic", "audioinput"], ["speaker", "audiooutput"], ["ringer", "audiooutput"]]) {
    const those = all.filter((d) => d.kind === kind && d.deviceId && !["default", "communications"].includes(d.deviceId));
    $(id).replaceChildren(new Option("Automatic (recommended)", ""), ...those.map((d, i) => new Option(d.label || `Number ${i + 1}`, d.deviceId)));
    if (prefs[id] && !those.some((d) => d.deviceId === prefs[id])) $(id).append(new Option("Not connected at the moment", prefs[id]));
  }
  showPrefs();
}
function showPrefs() {
  for (const id of ["mic", "speaker", "ringer", "volume"]) $(id).value = prefs[id];
  for (const id of ["clean", "intercom"]) $(id).checked = prefs[id];
  show("speakerbox", !!HTMLMediaElement.prototype.setSinkId);
  show("ringerbox", !!window.AudioContext?.prototype.setSinkId);
  const may = window.Notification?.permission;
  show("noticebox", !!may);
  show("allow", may === "default");
  $("noticestate").textContent = { granted: "It is on: when this page is not in front, a message on your screen tells you who is calling.",
    denied: "It was refused. To change that, click the icon to the left of this page's address and allow notifications." }[may]
    ?? "A message on your screen tells you who is calling when this page is not in front. Recommended: otherwise you only hear it ring.";
}
function prefer(id, value) {
  prefs = { ...prefs, [id]: value };
  saved.set("prefs", prefs);
}

// --- one call ---
let call = null, clearing = 0, settingsOpen = false;
const NO_MICROPHONE = "The browser only allows calls on a secure page. Open this page with https:// at the beginning, or ask your administrator to turn HTTPS on.";
const microphone = () => !!navigator.mediaDevices?.getUserMedia;

/** Get the microphone and make the connection that the audio will take. */
async function wire(c) {
  if (!microphone()) throw new Error(NO_MICROPHONE);
  try {
    c.stream = await listen();
  } catch (e) {
    throw new Error(e.name === "NotFoundError" ? "There is no microphone on this computer." : "Allow this page to use the microphone, then try again.");
  }
  // They have gone in the meantime.
  if (c.over) return close(c);
  c.pc = new RTCPeerConnection({ bundlePolicy: "max-bundle" });
  through($("audio"), prefs.speaker);
  c.pc.ontrack = (e) => { $("audio").srcObject = e.streams[0] ?? new MediaStream([e.track]); };
  c.pc.onconnectionstatechange = () => {
    if (c === call && c.pc.connectionState === "failed") complain("No audio is getting through between this browser and the phone system.");
  };
}
function close(c) {
  c.stream?.getTracks().forEach((t) => t.stop());
  c.pc?.close();
}

async function dial(number) {
  number = number.trim();
  number = number.replace(/[\s().-]/g, "");
  if (!number || call || !registered) return;
  complain("");
  const c = call = { id: random(), state: "calling", out: true, number, name: "", local: `${account.name ? `"${account.name.replace(/[\\"\r\n]/g, "")}" ` : ""}<${aor()}>;tag=${random(4)}`, at: Date.now() };
  c.remote = `<sip:${userPart(number)}@${account.domain}>`;
  c.target = uriOf(c.remote);
  paint();
  try {
    await wire(c);
    if (c.over) return;
    c.stream.getTracks().forEach((t) => c.pc.addTrack(t, c.stream));
    await c.pc.setLocalDescription(await c.pc.createOffer());
  } catch (e) {
    complain(e.message);
    return finish("");
  }
  if (c.over) return;
  request("INVITE", c.target, c, [], c.pc.localDescription.sdp, (r) => progress(c, r));
}

async function progress(c, r) {
  if (r.status < 200) {
    c.proceeding = true;
    if (c.over) return cancel(c);
    if (r.status === 180) { c.state = "ringing"; ring("back"); paint(); }
    if (r.body && !c.early) { c.early = true; ring(); await describe(c, "pranswer", r.body); }
    return;
  }
  if (r.status < 300) {
    c.remote = r.get("To");
    c.target = uriOf(r.get("Contact")) || c.target;
    c.answered = true;
    ack(c);
    if (c.over) return bye(c);
    ring();
    if (!await describe(c, "answer", r.body)) return;
    return connected(c);
  }
  if (c.over) return;
  const why = { 404: "There is no such number", 480: "Not available", 486: "Busy", 600: "Busy", 603: "Declined", 403: "You may not call this number", 503: "The phone system cannot place this call now" };
  finish(why[r.status] || "The call did not go through");
}
async function describe(c, type, sdp) {
  try {
    await c.pc.setRemoteDescription({ type, sdp });
    return true;
  } catch (e) {
    if (c.over) return false;
    console.error(e);
    complain("This browser and the phone system could not agree on how to send audio.");
    hangUp();
    return false;
  }
}
function ack(c) {
  send(`ACK ${c.target} SIP/2.0`, [
    ["Via", `SIP/2.0/${location.protocol === "https:" ? "WSS" : "WS"} ${here};branch=z9hG4bK${random()}`], ["Max-Forwards", "70"],
    ["From", c.local], ["To", c.remote], ["Call-ID", c.id], ["CSeq", `${c.cseq} ACK`],
  ]);
}
function cancel(c) {
  if (c.cancelled) return;
  c.cancelled = true;
  send(`CANCEL ${c.target} SIP/2.0`, [
    ["Via", `SIP/2.0/${location.protocol === "https:" ? "WSS" : "WS"} ${here};branch=${c.branch}`], ["Max-Forwards", "70"],
    ["From", c.local], ["To", c.remote], ["Call-ID", c.id], ["CSeq", `${c.cseq} CANCEL`],
  ]);
}
const bye = (c) => request("BYE", c.target, c);

function ringing(m) {
  if (tagOf(m.get("To"))) return respond(m, 481, "No Such Call");
  if (call) return respond(m, 486, "Busy Here");
  const tag = random(4);
  call = {
    id: m.get("Call-ID"), state: "incoming", number: numberOf(m.get("From")), name: nameOf(m.get("From")), invite: m, tag,
    local: `${m.get("To")};tag=${tag}`, remote: m.get("From"), target: uriOf(m.get("Contact")), at: Date.now(),
  };
  respond(m, 180, "Ringing", [], null, tag);
  complain("");
  paint();
  if (prefs.intercom && /answer-after=0/i.test(m.get("Call-Info"))) return answer();
  ring("in");
  if (document.hidden && window.Notification?.permission === "granted") {
    const n = call.notice = new Notification("Call from " + (call.name || call.number), { tag: "call", requireInteraction: true });
    n.onclick = () => { window.focus(); n.close(); };
  }
}
async function answer() {
  const c = call;
  if (c?.state !== "incoming" || c.answering) return;
  c.answering = true;
  ring();
  paint();
  try {
    await wire(c);
    if (c.over) return;
    await c.pc.setRemoteDescription({ type: "offer", sdp: c.invite.body });
    c.stream.getTracks().forEach((t) => c.pc.addTrack(t, c.stream));
    await c.pc.setLocalDescription(await c.pc.createAnswer());
  } catch (e) {
    if (c.over) return;
    complain(e.message);
    respond(c.invite, 480, "Temporarily Unavailable", [], null, c.tag);
    return finish("");
  }
  if (c.over) return;
  respond(c.invite, 200, "OK", [], c.pc.localDescription.sdp, c.tag);
  c.answered = true;
  connected(c);
}
/** The phone system wants to change something about the call. */
async function renegotiate(m) {
  const c = call;
  if (!c.pc || !m.body) return respond(m, 488, "Not Acceptable Here");
  try {
    await c.pc.setRemoteDescription({ type: "offer", sdp: m.body });
    await c.pc.setLocalDescription(await c.pc.createAnswer());
    respond(m, 200, "OK", [], c.pc.localDescription.sdp);
  } catch (e) {
    console.error(e);
    respond(m, 488, "Not Acceptable Here");
  }
}
function connected(c) {
  c.state = "up";
  c.since = Date.now();
  c.ticking = setInterval(paint, 1000);
  paint();
}

function hangUp() {
  const c = call;
  if (!c) return;
  if (c.state === "incoming") {
    respond(c.invite, 603, "Decline", [], null, c.tag);
  } else if (c.answered) {
    bye(c);
  } else if (c.proceeding) {
    cancel(c);
  } // else it is cancelled as soon as it has got anywhere
  finish(c.state === "incoming" ? "Declined" : "Call ended");
}
function finish(text, missed) {
  const c = call;
  if (!c) return;
  c.over = true;
  call = null;
  ring();
  clearInterval(c.ticking);
  c.notice?.close();
  close(c);
  $("audio").srcObject = null;
  remember(c, missed);
  show("to", false);
  $("keypad").setAttribute("aria-expanded", "false");
  $("number").value = "";
  paint();
  if (text && registered) {
    status("live", text);
    clearTimeout(clearing);
    clearing = setTimeout(() => { if (!call && registered) status("live", "Ready"); }, 4000);
  }
}

async function hold() {
  const c = call;
  if (c?.state !== "up" || c.changing) return;
  c.changing = true;
  const on = !c.held, way = c.pc.getTransceivers()[0];
  way.direction = on ? "sendonly" : "sendrecv";
  try {
    await c.pc.setLocalDescription(await c.pc.createOffer());
    const r = await new Promise((done) => request("INVITE", c.target, c, [], c.pc.localDescription.sdp, (r) => r.status >= 200 && done(r)));
    if (r.status >= 300) throw new Error(`hold was refused: ${r.status}`);
    ack(c);
    await c.pc.setRemoteDescription({ type: "answer", sdp: r.body });
    c.held = on;
  } catch (e) {
    if (!c.over) {
      console.error(e);
      if (c.pc.signalingState === "have-local-offer") await c.pc.setLocalDescription({ type: "rollback" });
      way.direction = c.held ? "sendonly" : "sendrecv";
    }
  }
  c.changing = false;
  paint();
}
function mute() {
  if (!call?.stream) return;
  call.muted = !call.muted;
  call.stream.getAudioTracks().forEach((t) => { t.enabled = !call.muted; });
  paint();
}
function transfer(number) {
  number = number.replace(/[\s().-]/g, "");
  if (call?.state !== "up" || !number) return;
  const c = call;
  $("state").textContent = "Transferring…";
  request("REFER", c.target, c, [["Refer-To", `<sip:${userPart(number)}@${account.domain}>`], ["Referred-By", `<${aor()}>`]], null, (r) => {
    if (r.status >= 300 && !c.over) complain("That call could not be transferred.");
  });
  show("to", false);
}
function press(key) {
  if (call?.state === "up") {
    call.pc.getSenders()[0]?.dtmf?.insertDTMF(key, 160, 60);
    $("number").value += key;
    beep(key);
  } else if (!call) {
    $("number").value += key;
  }
}

// --- sounds ---
let sounds = null, noise = null;
function ring(kind) {
  if (noise?.kind === kind) return;
  clearInterval(noise?.timer);
  noise?.gain?.disconnect();
  noise = null;
  if (!kind) return;
  sounds ??= new AudioContext();
  sounds.resume().catch(() => {});
  const gain = sounds.createGain();
  gain.connect(sounds.destination);
  gain.gain.value = kind === "in" ? prefs.volume : 1;
  through(sounds, kind === "in" ? prefs.ringer : prefs.speaker);
  const [tones, on, every] = kind === "in" ? [[660, 880], 1, 3] : [[400, 450], 2, 5];
  const once = () => tones.forEach((f) => tone(f, on, gain, 0.08));
  noise = { kind, gain, timer: setInterval(once, every * 1000) };
  once();
}
function tone(frequency, seconds, to, volume) {
  const o = sounds.createOscillator(), g = sounds.createGain(), t = sounds.currentTime;
  o.frequency.value = frequency;
  g.gain.setValueAtTime(volume, t);
  g.gain.setTargetAtTime(0, t + seconds - 0.03, 0.01);
  o.connect(g).connect(to);
  o.start(t);
  o.stop(t + seconds + 0.05);
}
function beep(key) {
  sounds ??= new AudioContext();
  through(sounds, prefs.speaker);
  const i = "123456789*0#".indexOf(key);
  [[697, 770, 852, 941][Math.floor(i / 3)], [1209, 1336, 1477][i % 3]].forEach((f) => tone(f, 0.12, sounds.destination, 0.05));
}

// --- the page ---
function paint() {
  const c = call;
  show("login", !account);
  show("out", !!account && !c);
  $("me").textContent = account ? account.name || account.number : "Phone";
  document.title = c ? `${c.state === "incoming" ? "Call from" : "On a call with"} ${c.name || c.number}` : "Phone";
  show("call", !!c);
  show("gear", !!account && !c);
  show("settings", !!account && !c && settingsOpen);
  $("gear").setAttribute("aria-expanded", settingsOpen);
  show("dial", !!account && !(settingsOpen && !c) && (!c || $("keypad").getAttribute("aria-expanded") === "true"));
  show("callbutton", !c);
  show("voicemail", !c);
  show("recent", !!account && !c && !settingsOpen && calls.length > 0);
  if (!c) return;
  $("who").textContent = c.name || c.number || "Unknown caller";
  $("whonumber").textContent = c.name ? c.number : "";
  const s = c.since ? Math.floor((Date.now() - c.since) / 1000) : 0;
  const time = `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
  // As on the switchboard: dashed while it rings, slack on hold, tight while you talk.
  const shape = c.state !== "up" ? "ringing" : c.held ? "held" : "";
  $("cord").className = "cord " + shape + (c.state === "incoming" ? " theirs" : "");
  $("line-shape").setAttribute("d", { "": "M0,12 Q50,17 100,12", ringing: "M0,12 Q46,16 91,12", held: "M0,12 C28,31 72,31 100,12" }[shape]);
  $("plug").classList.toggle("in", c.state === "up");
  $("lamp").className = "lamp " + (c.state !== "up" ? "warn" : c.held ? "purple" : "ok");
  $("state").textContent = { calling: "Calling…", ringing: "Ringing…", incoming: c.answering ? "Answering…" : "is calling you", up: c.held ? "On hold" : "Talking" }[c.state];
  $("clock").textContent = c.since ? time : "";
  show("incoming", c.state === "incoming");
  show("hangup", c.state !== "incoming");
  show("during", c.state === "up");
  for (const [id, on] of [["mute", !!c.muted], ["hold", !!c.held]]) {
    $(id).classList.toggle("on", on);
  }
  $("hold").textContent = c.held ? "Resume" : "Hold";
  $("mute").textContent = c.muted ? "Unmute" : "Mute";
}

let calls = saved.get("calls", []);
function remember(c, missed) {
  if (!c.number) return;
  calls = [{ number: c.number, name: c.name, at: c.at, out: !!c.out, missed: !!missed }, ...calls].slice(0, 20);
  saved.set("calls", calls);
  list();
}
function list() {
  $("log").replaceChildren(...calls.map((c) => {
    const b = document.createElement("button"), who = document.createElement("span"), when = document.createElement("span");
    who.className = "t" + (c.missed ? " missed" : "");
    who.textContent = `${c.out ? "↗" : "↙"} ${c.name ? `${c.name} (${c.number})` : c.number}`;
    const at = new Date(c.at), today = at.toDateString() === new Date().toDateString();
    when.className = "muted";
    when.textContent = at.toLocaleString([], today ? { timeStyle: "short" } : { month: "short", day: "numeric" });
    b.append(who, when);
    b.setAttribute("aria-label", `Call ${c.name || c.number}${c.missed ? ", missed" : ""}`);
    b.onclick = () => dial(c.number);
    const li = document.createElement("li");
    li.append(b);
    return li;
  }));
}

function signIn(a) {
  account = a;
  challenge = null;
  paint();
  connect();
}
function signOut() {
  if (registered) register(0);
  account = null;
  settingsOpen = false;
  registered = false;
  calls = [];
  saved.set("account", null);
  saved.set("calls", calls);
  list();
  const ws = socket;
  setTimeout(() => ws?.close(), 500); // after it has been told
  socket = null;
  status("", "");
  paint();
}

for (const [key, letters] of [["1", ""], ["2", "ABC"], ["3", "DEF"], ["4", "GHI"], ["5", "JKL"], ["6", "MNO"], ["7", "PQRS"], ["8", "TUV"], ["9", "WXYZ"], ["*", ""], ["0", "+"], ["#", ""]]) {
  const b = document.createElement("button"), small = document.createElement("small");
  b.type = "button";
  small.textContent = letters;
  b.append(key, small);
  b.setAttribute("aria-label", { "*": "star", "#": "hash" }[key] || key);
  b.onclick = () => press(key);
  $("keys").append(b);
}
$("login").onsubmit = (e) => {
  e.preventDefault();
  window.Notification?.requestPermission?.();
  signIn({ number: $("user").value.trim(), password: $("pass").value, domain: location.hostname });
  $("pass").value = "";
};
$("dialform").onsubmit = (e) => { e.preventDefault(); dial($("number").value); };
$("callbutton").onclick = () => $("number").value ? dial($("number").value) : ($("number").value = calls.find((c) => c.out)?.number ?? "");
$("voicemail").onclick = () => dial("*97");
$("answer").onclick = answer;
$("decline").onclick = $("hangup").onclick = hangUp;
$("mute").onclick = mute;
$("hold").onclick = hold;
$("keypad").onclick = () => { $("keypad").setAttribute("aria-expanded", $("keypad").getAttribute("aria-expanded") !== "true"); $("number").value = ""; paint(); };
$("transfer").onclick = () => { show("to", $("to").hidden); $("tonumber").value = ""; $("tonumber").focus(); };
$("to").onsubmit = (e) => { e.preventDefault(); transfer($("tonumber").value); };
$("out").onclick = signOut;
const closeSettings = () => { settingsOpen = false; ring(); paint(); };
$("gear").onclick = () => settingsOpen ? closeSettings() : openSettings();
$("closesettings").onclick = closeSettings;
for (const id of ["mic", "speaker", "ringer"]) $(id).onchange = () => prefer(id, $(id).value);
$("volume").onchange = () => prefer("volume", Number($("volume").value));
for (const id of ["clean", "intercom"]) $(id).onchange = () => prefer(id, $(id).checked);
$("tryring").onclick = () => { ring(); ring("in"); setTimeout(() => { if (!call) ring(); }, 1500); };
$("allow").onclick = async () => { await Notification.requestPermission(); showPrefs(); };
$("defaults").onclick = () => { prefs = { ...RECOMMENDED }; saved.set("prefs", prefs); showPrefs(); };
$("number").addEventListener("keydown", (e) => {
  // During a call the keys are heard at the other end.
  if (call && /^[0-9*#]$/.test(e.key)) { e.preventDefault(); press(e.key); }
});
addEventListener("pagehide", () => {
  if (call) hangUp();
  if (registered) register(0);
});
addEventListener("pageshow", (e) => { if (e.persisted && account) connect(); });

(function start() {
  const link = new URLSearchParams(location.hash.slice(1));
  if (!isSecureContext && HTTPS_PORT) {
    return location.replace(`https://${location.hostname}:${HTTPS_PORT}/phone${location.hash}`);
  }
  let a = saved.get("account");
  if (link.get("n") && link.get("p")) {
    a = { number: link.get("n"), password: link.get("p"), domain: link.get("d") || location.hostname, name: link.get("l") || "" };
    // Keep the password out of the address bar and the history.
    history.replaceState(null, "", location.pathname);
  }
  list();
  if (!microphone()) complain(NO_MICROPHONE);
  if (a) signIn(a); else paint();
})();

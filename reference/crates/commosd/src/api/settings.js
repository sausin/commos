
// ---- Settings --------------------------------------------------------------------------------
//
// Two ways through the same options. "Choose for me" asks what kind of place this is and fills in the
// rest. "Every option" goes through all of them, a step at a time. Both only collect choices in `draft`,
// show them once more, and then save them together.

let S = null;       // what the server says there is to choose
let draft = {};     // what has been chosen here and not saved yet
let wiz = null;     // { steps, at, wrong } while going through the options
const UNDO = Symbol("go by the file, or the default, again");

const now = (key) => !(key in draft) ? S.settings[key].value : draft[key] === UNDO ? S.settings[key].otherwise : draft[key];
const same = (a, b) => JSON.stringify(a ?? null) === JSON.stringify(b ?? null);
function pick(key, value) {
  if (value !== UNDO && !SECRETS.has(key) && same(value, S.settings[key].value)) delete draft[key];
  else draft[key] = value;
  // The first time there is an email server, begin with what suits nearly all of them.
  if (key !== "smtp.host" || S.settings[key].value) return;
  for (const o of OPTIONS.filter((x) => x.key.startsWith("smtp.") && x.best !== undefined)) {
    if (!value) delete draft[o.key]; else if (now(o.key) == null) draft[o.key] = o.best;
  }
}
const secret = () => [...crypto.getRandomValues(new Uint8Array(14))].map((b) => "abcdefghjkmnpqrstuvwxyzACDEFGHJKLMNPQRSTUVWXYZ2345679"[b % 53]).join("");

// Countries by calling code. Their names come from the browser.
const CALLING = "AD376 AE971 AF93 AG1 AI1 AL355 AM374 AO244 AR54 AS1 AT43 AU61 AW297 AZ994 BA387 BB1 BD880 BE32 BF226 BG359 BH973 BI257 BJ229 BM1 BN673 BO591 BR55 BS1 BT975 BW267 BY375 BZ501 CA1 CD243 CF236 CG242 CH41 CI225 CK682 CL56 CM237 CN86 CO57 CR506 CU53 CV238 CW599 CY357 CZ420 DE49 DJ253 DK45 DM1 DO1 DZ213 EC593 EE372 EG20 ER291 ES34 ET251 FI358 FJ679 FM691 FO298 FR33 GA241 GB44 GD1 GE995 GF594 GG44 GH233 GI350 GL299 GM220 GN224 GP590 GQ240 GR30 GT502 GU1 GW245 GY592 HK852 HN504 HR385 HT509 HU36 ID62 IE353 IL972 IM44 IN91 IQ964 IR98 IS354 IT39 JE44 JM1 JO962 JP81 KE254 KG996 KH855 KI686 KM269 KN1 KP850 KR82 KW965 KY1 KZ7 LA856 LB961 LC1 LI423 LK94 LR231 LS266 LT370 LU352 LV371 LY218 MA212 MC377 MD373 ME382 MG261 MH692 MK389 ML223 MM95 MN976 MO853 MQ596 MR222 MS1 MT356 MU230 MV960 MW265 MX52 MY60 MZ258 NA264 NC687 NE227 NG234 NI505 NL31 NO47 NP977 NR674 NZ64 OM968 PA507 PE51 PF689 PG675 PH63 PK92 PL48 PR1 PS970 PT351 PW680 PY595 QA974 RE262 RO40 RS381 RU7 RW250 SA966 SB677 SC248 SD249 SE46 SG65 SI386 SK421 SL232 SM378 SN221 SO252 SR597 SS211 ST239 SV503 SX1 SY963 SZ268 TC1 TD235 TG228 TH66 TJ992 TL670 TM993 TN216 TO676 TR90 TT1 TV688 TW886 TZ255 UA380 UG256 US1 UY598 UZ998 VC1 VE58 VG1 VI1 VN84 VU678 WS685 XK383 YE967 YT262 ZA27 ZM260 ZW263"
  .split(" ").map((c) => [c.slice(0, 2), c.slice(2)]);
const countryName = (() => { try { const n = new Intl.DisplayNames([], { type: "region" }); return (r) => n.of(r); } catch { return (r) => r; } })();
const REGION = (() => { try { return new Intl.Locale(navigator.language).region || ""; } catch { return ""; } })();
/** The country a calling code most likely stands for: ours, the biggest, or the only one. */
const countryOf = (code) => { const all = CALLING.filter(([, c]) => c === code).map(([r]) => r); return [REGION, "US", "GB", "RU", "AU", "IT", "NO"].find((r) => all.includes(r)) || all[0]; };
const ourZone = Intl.DateTimeFormat().resolvedOptions().timeZone;
const emergency = () => S.found.emergency[now("default_country_code")] || ["112"];
const port = (a) => a ? Number(String(a).split(":").pop()) : null;
const mainAddress = () => (S.found.interfaces.find((i) => i.is_primary) || S.found.interfaces[0] || {}).ipv4;

/**
 * Every option. `what` says what it does, `why` why we recommend what we do. `best` is that
 * recommendation, `if` whether it matters at the moment.
 */
const STEPS = [
  { id: "place", title: "Where you are", about: "So that numbers, clocks and emergency calls are right.",
    sum: () => `${countryName(countryOf(now("default_country_code")) || "") || ""} (+${now("default_country_code")}) · ${now("timezone") || "no time zone"}`,
    options: [
      { key: "default_country_code", label: "Country", type: "country",
        what: "Numbers dialled without a country code are taken to be in this country. It also decides which calls count as international, and which numbers call the emergency services.",
        best: () => S.settings.default_country_code.from === "default" && (CALLING.find(([r]) => r === REGION) || [])[1], why: "Your browser is set to this country." },
      { key: "timezone", label: "Time zone", type: "zone",
        what: "Phones show the time of this place, and opening hours go by it.",
        best: () => S.settings.timezone.from === "default" && ourZone, why: "The computer you are at now is in it." },
      { key: "emergency_numbers", label: "More emergency numbers", type: "numbers", placeholder: "117, 118",
        what: () => `${emergency().join(" and ")} always ${emergency().length > 1 ? "work" : "works"} here: such a call goes straight out, whatever else is set. Add others that are used where you are.`,
        why: "Leave this empty unless a number people know is missing. No extension can have a number you put here." },
    ] },
  { id: "answer", title: "When nobody answers", about: "What a caller hears, and how soon.",
    sum: () => `${now("no_answer_rings")} rings, then ${now("voicemail_enabled") ? "voicemail" : "“not available”"} · ${now("music_on_hold") ? "music" : "silence"} on hold`,
    options: [
      { key: "voicemail_enabled", label: "Voicemail", type: "flag", best: true,
        what: "A caller who gets no answer can leave a message. The phone's message light comes on; dial *97 to listen.",
        why: "Without it, callers are told that nobody is available and are cut off." },
      { key: "no_answer_rings", label: "How long phones ring", type: "whole", unit: "rings", min: 1, max: 20, best: 5,
        what: "How often a phone rings before the call goes to voicemail. One ring is about six seconds. Groups, queues and forwarding have times of their own.",
        why: "Half a minute is enough to walk back to a desk, and few callers hang up before then." },
      { key: "on_decline", label: "When somebody presses Decline", type: "choice", best: "announce", what: "They saw the call and do not want it now. The caller can be told in three ways.",
        why: "If you say so, the caller knows that calling again at once is no use, and can still leave a message.",
        choices: [["announce", "Say so", "The caller hears that the person is not available, and can press 1 to leave a message."],
          ["voicemail", "Straight to voicemail", "As if nobody had answered. Good for guests, and for people who do not want it known that they declined."],
          ["busy", "Busy tone", "The caller only hears that it is busy, and cannot leave a message."]] },
      { key: "music_on_hold", label: "Music on hold", type: "flag", best: true,
        what: "Whoever is put on hold, parked or waiting in a queue hears music.", why: "In silence, people think they have been cut off." },
    ] },
  { id: "out", title: "Calling out", about: "Protection against large phone bills. Who may call what in more detail is under Outside lines.",
    sum: () => (now("allow_international") ? "International calls allowed" : "No international calls") + (now("max_concurrent_calls") ? ` · at most ${now("max_concurrent_calls")} calls at once` : ""),
    options: [
      { key: "allow_international", label: "International calls", type: "flag", best: false,
        what: "Whether anybody can call abroad through your outside lines.",
        why: "If somebody gets hold of a phone's password, expensive calls abroad are the first thing they try. Turn it on only if you call abroad." },
      { key: "max_concurrent_calls", label: "Most calls at once", type: "whole", min: 1, max: 10000, none: "No limit", best: null,
        what: "Further calls are refused until one ends. Calls between your own phones count as well; emergency calls always go through.",
        why: "Your phone company has a limit already. Set one here if calls sound bad when it gets busy, because the internet connection is slow." },
    ] },
  { id: "record", title: "Recording calls", about: "Off unless you turn it on.",
    sum: () => !now("record_calls") ? "Off" : "Every call, kept " + (now("recordings_keep_days") ? now("recordings_keep_days") + " days" : "until you delete it"),
    options: [
      { key: "record_calls", label: "Record calls", type: "flag", best: false,
        what: "Both sides of every call are recorded, to be played and downloaded under Messages.",
        why: "In many countries you must tell callers first, or have their consent. CommOS does not tell them by itself: put it in the greeting they hear." },
      { key: "recordings_keep_days", label: "Delete recordings after", type: "whole", unit: "days", min: 1, max: 36500, none: "Never", best: 90, if: () => now("record_calls"), 
        what: "Older ones are deleted for good, including those there are already.",
        why: "Three months settles most disputes. Privacy law often says not to keep them longer than you need, and a year of a busy office can fill a small disk." },
      { key: "recordings_dir", label: "Where to keep them", type: "folder", none: "On this box", best: null, placeholder: "/mnt/nas/commos", if: () => now("record_calls"),
        what: "A folder on another disk, or on a network drive that is connected to this box. If it is away for a while, recordings wait here and are moved later.",
        why: "Simplest. Name a folder if the box runs from a memory card, which is small and wears out." },
      { key: "recordings_min_free_mb", label: "Always leave free", type: "whole", unit: "MB", min: 0, max: 10000000, best: 500, if: () => now("record_calls"),
        what: "With less room than this on the disk, new calls are no longer recorded. The calls themselves go on.",
        why: "It keeps recordings from filling the disk that everything else needs too." },
    ] },
  { id: "email", title: "Email", about: "For voicemail as an attachment, and for alerts.",
    sum: () => now("smtp.host") ? `Through ${now("smtp.host")}` + (Object.keys(now("smtp.mailboxes") || {}).length ? ` · voicemail of ${Object.keys(now("smtp.mailboxes")).length} extensions` : "") : "Not set up",
    options: [
      { key: "smtp.host", label: "Email server for sending", type: "text", placeholder: "smtp.example.com", none: true,
        what: "Your email provider calls it “outgoing server” or “SMTP server”. Leave it empty to send no email." },
      { key: "smtp.port", label: "Port", type: "whole", min: 1, max: 65535, best: 587, if: () => now("smtp.host"), what: "The number your provider gives with the server.", why: "Nearly all use 587, some 465." },
      { key: "smtp.encryption", label: "Encryption", type: "choice", best: "auto", if: () => now("smtp.host"), what: "Whether others on the way could read the emails and the password.",
        why: "It encrypts with every provider on the internet that can.",
        choices: [["auto", "Whenever possible", "Servers in your own network may do without."], ["required", "Always", "If the server cannot, nothing is sent."], ["off", "Never", "Only for an old server in your own network."]] },
      { key: "smtp.from", label: "Sent from", type: "text", input: "email", placeholder: "phones@example.com", if: () => now("smtp.host"), what: "The address emails come from. Most providers accept only your own." },
      { key: "smtp.username", label: "User name", type: "text", none: true, if: () => now("smtp.host"), what: "Often the same email address. Leave it empty if the server wants no login." },
      { key: "smtp.password", label: "Password", type: "secret", none: true, if: () => now("smtp.host") && now("smtp.username"), what: "Many providers want an “app password” made for this, and not the one you read your email with." },
      { key: "smtp.mailboxes", label: "Send voicemail to", type: "mailboxes", if: () => now("smtp.host"), what: "Who gets an email when there is a new message. For more than one address, put commas between them." },
      { key: "smtp.attach_audio", label: "Attach the message", type: "flag", best: true, if: () => now("smtp.host"), what: "Send the recording along, so that it can be played from the email.", why: "Turn it off if messages are confidential: email is copied and forwarded easily." },
      { type: "try", if: () => now("smtp.host") && now("smtp.from") },
    ] },
  { id: "phones", title: "Desk phones", about: "What phones are told when they set themselves up. Restart a phone for it to notice.",
    sum: () => (now("phone_admin_password") ? "Locked" : "Not locked") + " · " + (now("require_sip_auth") ? "always log in" : "trusted on your network"),
    options: [
      { key: "phone_admin_password", label: "Password for the phones' own settings", type: "secret", make: true, none: true,
        what: "Every phone has a web page with its settings, and it comes with a password that everybody knows. This replaces it on Yealink, Grandstream, Snom and Fanvil phones.",
        why: "Set one wherever guests or customers can reach a phone or your network. You need it only to change something on the phone itself." },
      { key: "require_sip_auth", label: "Phones must always log in", type: "flag", best: false,
        what: "Phones on your own network may connect without a password. From the internet, and from browsers, one is always needed.",
        why: "It makes setting up phones easy, and is safe if only people you trust are on the network. Turn it on if guests share it. Phones that CommOS set up have their password already." },
      { key: "ntp_server", label: "Where phones get the time", type: "text", none: "From this box", placeholder: "pool.ntp.org",
        what: "The address of a time server.", why: "Leave it empty if this box gives the time to your network. If phones show a wrong time, enter pool.ntp.org, or your router's address." },
    ] },
  { id: "browsers", title: "Browsers and network", about: "Calling from a browser, and the addresses phones and browsers use.",
    sum: () => (port(now("https_listen")) ? "Browser calls on" : "Browser calls off") + " · " + now("media_ip"),
    options: [
      { key: "https_listen", label: "Secure web page and browser calls", type: "listen", port: 8443, best: () => "0.0.0.0:8443", needs: "encryption",
        what: "Serves this dashboard and the web phone over HTTPS. Browsers let a page use the microphone only over HTTPS, so without it nobody can call from a browser.",
        why: "Turning it off gains nothing. The first time, browsers warn that they do not know this box; under System, Encrypted connections, there is a file that ends that. Change the port only if another program uses it." },
      { key: "media_ip", label: "This box's address for phones", type: "address", best: () => S.settings.media_ip.from !== "here" && mainAddress(),
        what: "Phones and browsers sign in at this address and send their sound to it. If calls connect but nobody hears anything, it is usually wrong.",
        why: "This box uses it to reach the internet. Choose another if your phones are on a network of their own. After a change, restart the phones, so that they learn of it." },
      { key: "server_name", label: "This box's name", type: "text", none: "Its address is used", placeholder: "pbx.example.com",
        what: "Phones are told to connect to this name instead of the address above. With a certificate of your own for the name, they also fetch their settings encrypted.",
        why: "Leave it empty unless you have such a certificate, for example from Let's Encrypt. The name has to lead to the address above for every phone. Try it with one phone before you restart the others." },
      { key: "external_ip", label: "Address on the internet", type: "text", none: true, placeholder: "203.0.113.5",
        what: "Given to phone companies only, never to your phones.", why: "Leave it empty. Fill it in only if calls through an outside line have no sound, or never arrive, and your phone company asks for it." },
    ] },
  { id: "encrypt", title: "Encrypted calls", about: "For desk phones. Calls from a browser are always encrypted.",
    sum: () => !port(now("sips_listen")) ? "Desk phones are not encrypted" : now("phone_encryption") ? "Phones are set up to encrypt" : "Phones may encrypt",
    options: [
      { key: "sips_listen", label: "Encrypted phone connections", type: "listen", port: 5061, best: null, needs: "encryption",
        what: "Lets phones connect encrypted, so that nobody on the network can see who calls whom.",
        why: "In an office with a network of its own there is little to gain. Turn it on if phones connect over the internet, or over a network that strangers use too." },
      { key: "phone_encryption", label: "Set phones up to use it", type: "flag", best: true, if: () => port(now("sips_listen")),
        what: "Phones that set themselves up are told to encrypt the connection and the sound. It works with Yealink, Grandstream and Snom phones.",
        why: "Try it with one phone before you restart the others: old models may not accept this box's certificate." },
      { key: "srtp", label: "Encrypt sound when a phone offers it", type: "flag", best: true, if: () => port(now("sips_listen")),
        what: "Phones that connect encrypted usually offer this too. Phones that do not are answered as before.", why: "There is no reason to refuse it, except to find out why a phone has no sound." },
      { key: "trunk_srtp", label: "Encrypt sound to the phone company", type: "flag", best: false,
        what: "Offers encryption on outside lines that use an encrypted connection.", why: "Many phone companies refuse such calls. Turn it on only if yours says that it supports SRTP." },
    ] },
  { id: "safety", title: "Password and backups", about: "Who gets in here, and what is left if the box breaks.",
    sum: () => (now("admin_password") ? "Password set" : "No password") + " · " + (now("backup.keep") ? `a backup every night, ${now("backup.keep")} kept` : "no nightly backups"),
    options: [
      { key: "admin_password", label: "Password for this dashboard", type: "secret", make: true,
        what: "Asked for whenever somebody opens the dashboard. Any user name will do.",
        why: "Without one, everybody on your network can change everything here. Write it down: it cannot be shown again. If it is lost, somebody has to go to the box itself." },
      { key: "backup.keep", label: "Nightly backups to keep", type: "whole", min: 0, max: 365, best: 7,
        what: "Every night, settings, people, messages and passwords are put in one file. The oldest is deleted when there are more than this. 0 makes none.", why: "A week leaves time to notice that something went wrong." },
      { key: "backup.dir", label: "Where to keep them", type: "folder", none: "On this box", placeholder: "/mnt/nas/backups", if: () => now("backup.keep"),
        what: "A folder on another disk, or on a network drive that is connected to this box.",
        why: "Another disk is better: a backup on this box is gone when the box is. If you have none, download one now and then under System." },
      { key: "backup.recordings", label: "Call recordings too", type: "flag", best: false, if: () => now("backup.keep") && now("record_calls"),
        what: "Put recordings into the nightly backups.", why: "Every backup then holds all of them again, which can get very large." },
      { key: "backup.password", label: "Encrypt backups with a password", type: "secret", make: true, none: true, if: () => now("backup.keep"),
        what: "Without it, whoever has the file can read messages and passwords.",
        why: "Set one if backups leave this box. Keep it somewhere else: without it, a backup is of no use to anybody." },
    ] },
];
const OPTIONS = STEPS.flatMap((s) => s.options.filter((o) => o.key).map((o) => ({ ...o, step: s.id })));
const SECRETS = new Set(OPTIONS.filter((o) => o.type === "secret").map((o) => o.key));
const val = (x) => typeof x === "function" ? x() : x;
const matters = (o) => !o.if || !!o.if();

/** What suits most places of a kind, where that is not what is recommended to everybody. */
const KINDS = [
  ["office", "An office", "Voicemail after 5 rings. Nothing is recorded.", {}],
  ["hotel", "A hotel or guest house", "Rings a little longer, and a guest who declines a call gets a message instead. Phones are locked, and must log in.",
    { no_answer_rings: 6, on_decline: "voicemail", require_sip_auth: true }],
  ["desk", "A support or sales desk", "Rings shorter, so that callers are not kept waiting. Calls are recorded and kept for 90 days: you must tell callers.",
    { no_answer_rings: 3, record_calls: true, recordings_keep_days: 90 }],
  ["home", "A home or small shop", "Voicemail after 5 rings, also when a call is declined. Nothing is recorded.", { on_decline: "voicemail" }],
];
// What a kind of place decides. Everything else is left as it is.
const DECIDED = ["voicemail_enabled", "no_answer_rings", "on_decline", "music_on_hold", "record_calls", "recordings_min_free_mb", "srtp", "backup.keep"];
let kindOfPlace = null;
function suit(id) {
  const [, , , own] = KINDS.find((k) => k[0] === id);
  kindOfPlace = id;
  for (const key of new Set([...DECIDED, ...KINDS.flatMap((k) => Object.keys(k[3]))])) delete draft[key];
  for (const key of DECIDED) pick(key, val(OPTIONS.find((o) => o.key === key).best));
  for (const [key, value] of Object.entries(own)) pick(key, value);
  delete draft.phone_admin_password;
  if (id === "hotel" && !S.settings.phone_admin_password.value) {
    draft.phone_admin_password = secret();
    option("phone_admin_password").shown = true;
  }
  // Nobody has said where this is, so go by the browser. It is asked on the next page.
  for (const key of ["default_country_code", "timezone"]) if (!(key in draft) && val(option(key).best)) pick(key, val(option(key).best));
}
const option = (key) => OPTIONS.find((o) => o.key === key);
const QUICK = () => [
  { id: "kind", title: "What is it for?", about: "This fills in everything that depends on it. You can look at it, and change it, before it is saved.", kinds: true, options: [] },
  { id: "few", title: "What only you know", about: null, options: [option("default_country_code"), option("timezone"), option("allow_international"),
    ...(S.settings.admin_password.value ? [] : [option("admin_password")]),
    ...(kindOfPlace === "hotel" && !S.settings.phone_admin_password.value ? [option("phone_admin_password")] : [])] },
];

/** A value in words. */
function inWords(o, v) {
  if (o.type === "secret") return v ? "set" : "none";
  if (o.type === "flag") return v ? "on" : "off";
  if (o.type === "listen") return v ? "on, port " + port(v) : "off";
  if (o.type === "country") return (countryName(countryOf(v) || "US") || "") + " (+" + v + ")";
  if (o.type === "choice") return "“" + (o.choices.find((c) => c[0] === v) || [, v])[1] + "”";
  if (o.type === "numbers") return (v || []).join(", ") || "none";
  if (o.type === "mailboxes") return Object.keys(v || {}).length + " extensions";
  if (v == null || v === "") return typeof o.none === "string" ? o.none.toLowerCase() : "none";
  return v + (o.unit ? " " + o.unit : "");
}

// --- one option ---

/** On/off and either-or as buttons that show every answer. */
function answers(o, all, chosenNow, onpick) {
  const best = val(o.best);
  return h("div", { cls: "answers", role: "radiogroup", "aria-label": o.label }, all.map(([v, t, about], i) => h("label", { cls: same(v, chosenNow) ? "on" : null },
    h("input", { type: "radio", name: "s-" + o.key, id: "s-" + o.key + "-" + i, checked: same(v, chosenNow), onchange: () => onpick(v) }),
    h("span", null, h("b", null, t), best !== undefined && same(best, v) && h("em", null, "Recommended"), about && h("small", null, about)))));
}

function control(o) {
  const v = now(o.key), id = "s-" + o.key, set = (value, redraw) => { pick(o.key, value); if (redraw) paintWizard(); };
  const line = (attrs) => h("input", { id, value: v == null ? "" : v, autocomplete: "off", placeholder: o.placeholder, ...attrs });
  switch (o.type) {
    case "flag": return answers(o, [[true, "On"], [false, "Off"]], v, (x) => set(x, true));
    case "choice": return answers(o, o.choices, v, (x) => set(x, true));
    case "whole": {
      const n = h("input", { id, type: "number", min: o.min, max: o.max, value: v == null ? "" : v, disabled: o.none && v == null, oninput: () => pick(o.key, n.value === "" ? "" : Number(n.value)), onchange: soon });
      const box = h("div", { cls: "short" }, n, o.unit && h("span", null, o.unit));
      if (!o.none) return box;
      const no = tick(o.none, v == null);
      no.box.id = id + "-none";
      no.box.onchange = () => set(no.box.checked ? null : val(o.best) || o.min, true);
      return h("div", { cls: "short" }, box, no);
    }
    case "country": {
      const s = h("select", { id, onchange: () => set(s.value.slice(2), true) }, CALLING.map(([r, c]) => [countryName(r) || r, r, c]).sort((a, b) => a[0].localeCompare(b[0])).map(([n, r, c]) => h("option", { value: r + c }, `${n} (+${c})`)));
      s.value = (o.region && o.region.endsWith(v) ? o.region : countryOf(v) + v);
      s.addEventListener("change", () => (o.region = s.value), true);
      if (!s.value) { s.append(h("option", { value: "??" + v }, "+" + v)); s.value = "??" + v; }
      return s;
    }
    case "zone": {
      let zones = []; try { zones = Intl.supportedValuesOf("timeZone"); } catch { /* an old browser */ }
      if (!zones.length) return line({ oninput: (e) => set(e.target.value.trim()) });
      const groups = {};
      for (const z of new Set([...zones, "UTC", ...(v ? [v] : [])])) (groups[z.includes("/") ? z.split("/")[0] : "Other"] ??= []).push(z);
      const s = h("select", { id, onchange: () => set(s.value || null, true) }, h("option", { value: "" }, "None: phones keep their own"),
        Object.entries(groups).map(([g, all]) => h("optgroup", { label: g }, all.map((z) => h("option", { value: z }, z.replace(/^[^/]+\//, "").replace(/_/g, " "))))));
      s.value = v || "";
      return s;
    }
    case "listen": {
      const on = port(v), n = h("input", { id, type: "number", min: 1, max: 65535, value: on || "", "aria-label": "Port", oninput: () => pick(o.key, "0.0.0.0:" + n.value) });
      return h("div", null, answers({ ...o, best: undefined }, [["on", "On"], ["off", "Off"]], on == null ? "off" : "on", (x) => set(x === "off" ? null : same(S.settings[o.key].value, null) ? "0.0.0.0:" + o.port : S.settings[o.key].value, true)),
        on != null && h("div", { cls: "short" }, h("span", null, "Port"), n));
    }
    case "address": {
      const all = S.found.interfaces, other = !all.some((i) => i.ipv4 === v) || o.other;
      const typed = line({ hidden: !other, "aria-label": o.label, oninput: (e) => set(e.target.value.trim()) });
      const s = h("select", { id: id + "-pick", "aria-label": o.label, onchange: () => { o.other = s.value === ""; if (!o.other) pick(o.key, s.value); paintWizard(); } },
        all.map((i) => h("option", { value: i.ipv4 }, i.ipv4 + (i.name !== "?" ? " (" + i.name + (i.is_primary ? ", main connection" : "") + ")" : ""))), h("option", { value: "" }, "Another address…"));
      s.value = other ? "" : v;
      typed.style.marginTop = "8px";
      return h("div", null, s, typed);
    }
    case "folder": {
      const own = v != null || o.named;
      return h("div", null, answers({ ...o, best: undefined }, [[false, o.none], [true, "In another folder"]], !!own, (x) => { o.named = x; set(x ? S.settings[o.key].value || "" : null, true); }),
        own && line({ "aria-label": "Folder", oninput: (e) => set(e.target.value.trim()) }));
    }
    case "numbers": return line({ value: (v || []).join(", "), inputmode: "numeric", oninput: (e) => set(e.target.value.split(/[\s,;]+/).filter(Boolean)) });
    case "secret": {
      const typed = typeof draft[o.key] === "string" ? draft[o.key] : "", has = S.settings[o.key].value;
      const i = h("input", { id, type: typed && o.shown ? "text" : "password", value: typed, autocomplete: "new-password", placeholder: draft[o.key] === null ? "It will be removed" : has ? "One is set. Type another to change it" : "None",
        oninput: () => { if (i.value) draft[o.key] = i.value; else delete draft[o.key]; }, onchange: soon });
      return h("div", { cls: "short wide" }, i,
        o.make && h("button", { type: "button", id: id + "-make", onclick: () => { o.shown = true; draft[o.key] = secret(); paintWizard(); } }, "Make one up"),
        o.none && has && h("button", { type: "button", id: id + "-remove", onclick: () => { if (draft[o.key] === null) delete draft[o.key]; else draft[o.key] = null; paintWizard(); } }, draft[o.key] === null ? "Keep it" : "Remove it"));
    }
    case "mailboxes": {
      const to = { ...(v || {}) }, people = [...new Set([...D.extensions.map((e) => e.number), ...Object.keys(to)])].sort((a, b) => a.localeCompare(b, undefined, { numeric: true }));
      if (!people.length) return h("div", { cls: "hint" }, "There are no extensions yet. Come back here once there are.");
      return h("div", { cls: "picks", id }, people.map((n) => h("label", { cls: "mailbox" }, h("span", null, extName(n)),
        h("input", { value: to[n] || "", placeholder: "nobody", inputmode: "email", autocomplete: "off", oninput: (e) => { if (e.target.value.trim()) to[n] = e.target.value.trim(); else delete to[n]; set({ ...to }); } }))));
    }
    default: return line({ type: o.input || "text", oninput: (e) => set(e.target.value.trim()), onchange: soon });
  }
}

function tryEmail() {
  const to = text("", { type: "email", id: "s-try", placeholder: "you@example.com", autocomplete: "email" }), said = h("div", { cls: "help", role: "status" });
  return h("div", { cls: "option" }, h("label", { for: "s-try" }, "Try it"), h("p", null, "Sends a test with what is filled in above. Nothing needs to be saved for that."),
    h("div", { cls: "short wide" }, to, h("button", { type: "button", onclick: async (ev) => {
      const b = ev.target;
      b.disabled = true; said.className = "help"; said.textContent = "Sending…";
      try { await api("POST", "/settings/test-email", { to: to.value, ...collected("smtp.") }); said.textContent = "Sent. If it does not arrive, look among the unwanted emails."; }
      catch (e) { said.className = "problem"; said.textContent = "Not sent: " + e.message; }
      b.disabled = false;
    } }, "Send a test")), said);
}

function optionBox(o) {
  if (o.type === "try") return tryEmail();
  const s = S.settings[o.key], best = val(o.best), v = now(o.key);
  const cannot = o.needs && !S.found[o.needs];
  // A choice shows by itself which answer is recommended.
  const marked = ["flag", "choice"].includes(o.type);
  const advice = !marked && best !== undefined && best !== false && h("span", null, "Recommended: ", h("b", null, inWords(o, best)), ". ");
  const wrong = wiz.wrong && wiz.wrong.key === o.key;
  // What was chosen here can be taken back, if that leads anywhere else than to our advice.
  const back = s.from === "here" && !SECRETS.has(o.key) && !same(v, s.otherwise) && !same(best, s.otherwise) && (s.otherwise != null || !o.none);
  return h("div", { cls: "option" + (wrong ? " wrong" : ""), id: "o-" + o.key },
    h("label", { for: "s-" + o.key }, o.label), h("p", null, val(o.what)),
    cannot ? h("p", { cls: "problem" }, "This CommOS was built without encryption, so it cannot be turned on.") : control(o),
    wrong && h("div", { cls: "problem", role: "alert" }, wiz.wrong.why.replace(/^./, (c) => c.toUpperCase()) + "."),
    (o.why || advice) && h("div", { cls: "why" }, advice, o.why,
      !marked && best !== undefined && best !== false && !same(best, v) && !cannot && h("button", { type: "button", cls: "link", id: "s-" + o.key + "-use", onclick: () => { o.other = o.named = false; pick(o.key, best); paintWizard(); } }, "Use this")),
    back && h("div", { cls: "why" }, (same(s.otherwise, s.default) ? "Without your choice it is " : "The file pbx.yaml says ") + inWords(o, s.otherwise) + ".",
      h("button", { type: "button", cls: "link", onclick: () => { o.other = o.named = false; draft[o.key] = UNDO; paintWizard(); } }, "Go back to that")));
}

// --- the wizard ---

const changed = () => Object.keys(draft);
/** What to send: choices to make and to take back, of those whose names begin with `start`. */
function collected(start = "") {
  const mine = changed().filter((k) => k.startsWith(start));
  return { set: Object.fromEntries(mine.filter((k) => draft[k] !== UNDO).map((k) => [k, draft[k]])), forget: mine.filter((k) => draft[k] === UNDO) };
}
function begin(steps, at) { wiz = { steps, at, node: h("div") }; paintWizard(); show(); scrollTo(0, 0); }
function leave() { wiz = null; show(); scrollTo(0, 0); }

/** Go to a step, if what is on this one is all right. */
async function go(to) {
  const step = wiz.steps[wiz.at], back = to < wiz.at;
  wiz.wrong = null;
  if (step && !back) {
    if (step.kinds && !kindOfPlace) { wiz.wrong = { why: "Choose one to go on" }; return paintWizard(); }
    try { await api("POST", "/settings/check", collected()); }
    catch (e) { return complain(e); }
  }
  if (step && step.kinds) wiz.steps = QUICK();
  wiz.at = to;
  paintWizard();
  scrollTo(0, 0);
  const title = wiz.node.querySelector("h2");
  if (title) title.focus();
}
/** Show what is wrong where it is wrong, whichever step that is on. */
function complain(e) {
  const m = /^([a-z_.]+): (.*)$/s.exec(e.message), o = m && option(m[1]);
  wiz.wrong = o ? { key: o.key, why: m[2] } : { why: e.message };
  if (o && !(wiz.steps[wiz.at] || { options: [] }).options.some((x) => x.key === o.key)) {
    const at = wiz.steps.findIndex((s) => s.options.some((x) => x.key === o.key));
    if (at >= 0) wiz.at = at; else { wiz.steps = STEPS; wiz.at = STEPS.findIndex((s) => s.id === o.step); }
  }
  paintWizard();
  const at = o && document.getElementById("o-" + o.key);
  if (at) at.scrollIntoView({ block: "center" });
}

function review() {
  const all = OPTIONS.filter((o) => o.key in draft);
  const later = ["server_name" in draft && "Phones have to be restarted, to learn where to connect: People & phones, Restart. Start with one.", draft.media_ip && "Phones have to be restarted, to learn this box's new address: People & phones, Restart.",
    draft.phone_admin_password && "Phones take over their new password when they are restarted.",
    typeof draft.admin_password === "string" && "Afterwards you are asked for the new dashboard password. Have you written it down?",
    now("record_calls") && "record_calls" in draft && "Tell callers that calls are recorded, where the law asks for it."].filter(Boolean);
  return [
    h("h2", { tabindex: "-1" }, all.length ? "This will change" : "Nothing will change"),
    h("p", { cls: "hint" }, all.length ? "Look it over. Nothing has been saved yet." : "Everything already is the way you chose."),
    h("div", { cls: "changes" }, all.map((o) => h("div", { cls: "row" }, h("div", { cls: "main" }, h("div", { cls: "t" }, o.label),
      h("div", { cls: "s" }, SECRETS.has(o.key) ? (draft[o.key] === null ? "will be removed" : S.settings[o.key].value ? "a new one" : "will be set") : [inWords(o, S.settings[o.key].value), " → ", h("b", null, inWords(o, now(o.key)))])),
      h("div", { cls: "acts" }, h("button", { type: "button", onclick: () => { delete draft[o.key]; paintWizard(); } }, "Leave as it is"))))),
    later.length > 0 && h("ul", null, later.map((l) => h("li", null, l))),
  ];
}

function paintWizard() {
  if (!wiz) return;
  const had = document.activeElement && document.activeElement.id, { steps, at } = wiz, step = steps[at], last = at === steps.length;
  const quick = steps[0].kinds, names = [...steps.map((s) => s.title), "Look it over"];
  const shown = step && step.options.filter(matters);
  wiz.node.className = "wizard";
  wiz.node.replaceChildren(
    h("ol", { cls: "steps", "aria-label": "Steps" }, names.map((n, i) => h("li", { cls: i === at ? "on" : i < at ? "done" : null }, h("button", { type: "button", "aria-current": i === at ? "step" : null, disabled: quick && i > at, onclick: () => go(i) }, n,
      !quick && steps[i] && steps[i].options.some((o) => o.key in draft) && h("span", { cls: "touched" }, "changed"))))),
    h("section", { cls: "page" },
      h("div", { cls: "hint" }, `Step ${at + 1} of ${names.length}`),
      last ? review() : [h("h2", { tabindex: "-1" }, step.title), step.about && h("p", { cls: "hint" }, step.about),
        step.kinds && answers({ key: "kind", label: step.title }, KINDS, kindOfPlace, (k) => { suit(k); wiz.wrong = null; paintWizard(); }),
        shown.map(optionBox)],
      wiz.wrong && !wiz.wrong.key && h("div", { cls: "problem", role: "alert" }, wiz.wrong.why.replace(/^./, (c) => c.toUpperCase()) + "."),
      h("div", { cls: "formacts" }, h("button", { type: "button", onclick: () => { if (changed().length && !confirm("Leave without saving?")) return; draft = {}; kindOfPlace = null; leave(); } }, "Cancel"), h("span", { style: "flex:1" }),
        at > 0 && h("button", { type: "button", id: "w-back", onclick: () => go(at - 1) }, "Back"),
        !last && !quick && changed().length > 0 && at < steps.length - 1 && h("button", { type: "button", id: "w-finish", onclick: () => go(steps.length) }, "Finish"),
        last ? h("button", { type: "button", cls: "primary", onclick: saveAll }, changed().length ? "Save" : "Done") : h("button", { type: "button", id: "w-next", cls: "primary", onclick: () => go(at + 1) }, "Next"))));
  const el = had && document.getElementById(had);
  if (el && wiz.node.contains(el)) el.focus({ preventScroll: true });
}

/** Show what depends on what was just typed, once they have got to wherever they are going: the next field,
    or a button, which must still be there when they let go of it. */
let pressing = false;
addEventListener("pointerdown", () => (pressing = true), true);
for (const over of ["pointerup", "pointercancel"]) addEventListener(over, () => (pressing = false), true);
function soon() {
  if (!pressing) return void setTimeout(paintWizard);
  addEventListener("pointerup", () => setTimeout(paintWizard), { once: true });
}

async function saveAll(ev) {
  if (!changed().length) return leave();
  ev.target.disabled = true;
  try { await api("PATCH", "/settings", collected()); }
  catch (e) { return complain(e); }
  draft = {}; kindOfPlace = null;
  toast("Saved");
  leave();
}

// --- the page ---

async function apply(when) {
  const r = await api("POST", "/settings/apply", { when });
  if (r.restarting) { waitForIt(); return "Restarting. This page comes back by itself."; }
  return when === "quiet" ? "It will restart when the last call has ended" : "Nothing will happen until you say so";
}

// What is not to be changed from here, and why.
const ELSEWHERE = [
  ["listen", "Address and port of this dashboard. With a mistake here you could not come back to mend it."],
  ["sip_listen", "Port that phones connect to. Every phone would have to be told."],
  ["data_dir, database_url, object_storage", "Where everything is kept. Moving it takes more than changing this."],
  ["sip_tls_cert, sip_tls_key", "A certificate of your own, instead of the one CommOS makes and renews."],
  ["jwt_secret, dev_tokens", "How other programs sign in to the API."],
  ["sounds_dir, moh_dir, display_name_file", "Folders with announcements and music, and the name phones show for calls from CommOS itself."],
  ["sip_realm, log", "For people who maintain the box."],
];

async function settingsTab() {
  if (wiz) return wiz.node;
  if (org) return h("div", { cls: "notice" }, "Settings are for the whole box. Choose the box's own organisation at the top to see them.");
  [S] = await Promise.all([api("GET", "/settings"), need("extensions")]);
  const p = S.settings, untouched = Object.values(p).every((o) => o.from !== "here");
  return [
    S.restart_needed && h("div", { cls: "notice row" }, h("div", { cls: "main" }, h("div", { cls: "t" }, S.waiting ? "Waiting for the last call to end" : "Saved, but not in force yet"),
      h("div", { cls: "s" }, S.waiting ? "Then the phone system restarts, and the new settings are in force." : "The phone system has to restart for that. It takes a few seconds, and phones stay connected; calls that are going on would be cut off.")),
      h("div", { cls: "acts" }, S.waiting ? button("Not now", () => apply("later")) : S.found.calls && button("When nobody is on the phone", () => apply("quiet"), "primary"), button("Restart now", () => (!S.found.calls || confirm("Calls that are going on will be cut off. Restart now?")) && apply("now"), S.found.calls ? "" : "primary"))),
    !p.admin_password.value && h("div", { cls: "notice" }, "Everybody on your network can open this dashboard. ", h("button", { type: "button", cls: "link", onclick: () => begin(STEPS, STEPS.findIndex((s) => s.id === "safety")) }, "Set a password")),
    h("div", { cls: "two" },
      h("section", { cls: "card way" }, h("h2", null, "The quick way"), h("p", { cls: "hint" }, "Say what kind of place this is and answer a few questions. Everything else gets a value that suits it. Takes a minute."),
        h("button", { type: "button", cls: untouched ? "primary" : null, onclick: () => begin(QUICK(), 0) }, "Choose for me")),
      h("section", { cls: "card way" }, h("h2", null, "Every option, step by step"), h("p", { cls: "hint" }, "Goes through all settings. Each says what it does, what we recommend, and why. Stop at any time; nothing changes until you save."),
        h("button", { type: "button", onclick: () => begin(STEPS, 0) }, "Go through them"))),
    card("How it is set now", "Open one to change only that.", null, h("div", null, STEPS.map((s, i) => row({ title: s.title, sub: s.sum(), acts: opens("Change", () => begin(STEPS, i)) })))),
    card("Only on the box itself", "These are in the file pbx.yaml, because a mistake could lock you out. What you choose here wins over that file, which is never changed.", null,
      h("details", { style: "padding:0 16px" }, h("summary", null, "Show them"), ELSEWHERE.map(([k, why]) => h("div", { cls: "row" }, h("div", { cls: "main" }, h("div", { cls: "t" }, k), h("div", { cls: "s", style: "white-space:normal" }, why)))))),
  ];
}
addEventListener("beforeunload", (e) => { if (wiz && changed().length) e.preventDefault(); });

// Finding phones: what kind of place it is, which phones are on the network, and who gets which.

let setup = null;
const PLACE = { office: ["An office", "Everybody has a desk phone and a number of their own."], hospitality: ["A hotel or guest house", "A phone in every room, and some for the staff."], hospital: ["A hospital or care home", "Phones at beds, wards and stations."], home: ["A home or small shop", "A handful of phones."] };
const mac = (m) => String(m || "").toLowerCase().replace(/[^0-9a-f]/g, "");

async function look() {
  const s = setup, q = new URLSearchParams({ environment: s.place || "office", devices: s.count, http_port: location.protocol === "http:" ? location.port || 80 : 8080, tls: s.tls });
  if (s.network) q.set("interface", s.network);
  s.found = await api("GET", "/onboarding/suggest?" + q);
  s.network = s.found.selected_interface;
  s.series ??= s.found.extension_plan.recommended_series;
  // A number that has no phone yet is what a new phone is for.
  const taken = new Set([...D.extensions.filter((e) => e.mac).map((e) => e.number), ...s.phones.map((p) => p.number)]);
  let next = Number(s.series) || 100;
  for (const d of s.found.discovered_devices) {
    if (s.phones.some((p) => mac(p.mac) === mac(d.mac))) continue;
    const has = D.extensions.find((e) => e.mac && mac(e.mac) === mac(d.mac));
    while (taken.has(String(next))) next++;
    const number = has || !d.likely_phone ? "" : String(next);
    taken.add(number);
    s.phones.push({ mac: d.mac, ip: d.ip, vendor: d.vendor, likely: d.likely_phone, number, name: "", has: has && has.number });
  }
}

/** One phone, as the key it is going to be. */
function phoneKey(p) {
  const n = h("div", { cls: "found" + (p.number || p.has ? "" : " skip") });
  const number = text(p.number, { inputmode: "numeric", placeholder: "none", "aria-label": "Number for the phone " + p.mac, oninput: () => { p.number = number.value.trim(); n.classList.toggle("skip", !p.number); } });
  const name = text(p.name, { placeholder: "Name on its screen", "aria-label": "Name for the phone " + p.mac, oninput: () => (p.name = name.value) });
  n.append(h("div", { cls: "what" }, h("span", { cls: "lamp " + (p.ip ? "ok" : "grey") }), h("div", null, h("b", null, p.vendor || (p.byHand ? "Added by hand" : p.likely ? "Phone" : "Maybe not a phone")), h("div", { cls: "s" }, [p.ip, p.mac].filter(Boolean).join(" · ")))),
    ...(p.has ? [h("div", null, "Is already " + extName(p.has))] : [number, name]));
  if (p.byHand) n.append(h("button", { type: "button", "aria-label": "Remove", onclick: () => { setup.phones = setup.phones.filter((x) => x !== p); paintSetup(); } }, "✕"));
  return n;
}
function addByHand() {
  const m = text("", { required: true, placeholder: "00:15:65:aa:bb:cc" }), n = text("", { inputmode: "numeric", required: true, pattern: "[0-9]{1,12}", title: "digits only" }), name = text("");
  form("Add a phone that is not here yet", "It gets its number as soon as it is connected.", [field("Hardware address (MAC)", m, "12 letters and digits on a sticker under the phone, or on its box."), field("Number", n), field("Name on its screen", name)], async () => {
    if (mac(m.value).length !== 12) throw new Error("A hardware address has 12 digits and letters from A to F.");
    setup.phones.push({ mac: m.value.trim(), number: n.value.trim(), name: name.value, byHand: true });
    paintSetup();
    return "Added";
  }, "Add");
}
const wanted = () => setup.phones.filter((p) => p.number && !p.has);

const SETUP = [
  { title: "What is it for?", about: "This decides which numbers are suggested.", draw: () => {
    const n = text(setup.count, { id: "setup-count", type: "number", min: 0, max: 10000, oninput: () => (setup.count = Number(n.value)) });
    return [answers({ key: "place", label: "What is it for?" }, Object.entries(PLACE).map(([k, [t, a]]) => [k, t, a]), setup.place, (k) => { setup.place = k; setup.wrong = ""; setup.series = null; if (k === "home") setup.count = Math.min(setup.count, 5); paintSetup(); }),
      h("div", { cls: "option" }, h("label", { for: "setup-count" }, "How many phones will there be?"), h("p", null, "Each gets a number, also those that are not here yet. You can add more at any time."), h("div", { cls: "short" }, n, "phones"))];
  }, check: () => { if (!setup.place) throw new Error("Choose one to go on."); if (!(setup.count >= 0 && setup.count <= 10000)) throw new Error("Between 0 and 10000 phones."); setup.phones = setup.phones.filter((p) => p.byHand); return look(); } },
  { title: "Your phones", about: "Give each the number people dial to reach it, and a name. A phone without a number is left alone.", draw: () => {
    const s = setup, nets = s.found.interfaces, net = choice(s.network, nets.map((i) => [i.name, i.ipv4 + (i.is_primary ? " (main connection)" : "")]));
    net.id = "setup-net";
    net.onchange = () => { s.network = net.value; s.phones = s.phones.filter((p) => p.byHand); look().then(paintSetup, (e) => toast(e.message, true)); };
    const some = s.phones.filter((p) => p.likely || p.byHand || p.has), rest = s.phones.filter((p) => !some.includes(p));
    return [nets.length > 1 && h("div", { cls: "option" }, h("label", { for: "setup-net" }, "Network the phones are on"), net),
      h("div", { cls: "boardhead" }, h("b", { role: "status" }, some.length ? some.length === 1 ? "1 phone found" : some.length + " phones found" : "No phones found yet"), opens("Look again", async () => { await look(); paintSetup(); }), opens("Add one by hand", addByHand)),
      some.length ? h("div", { cls: "founds" }, some.map(phoneKey)) : h("p", { cls: "hint" }, "Connect them to the network and to power, wait a minute, and look again. You can also go on without: a phone gets its number when it turns up."),
      rest.length > 0 && h("details", null, h("summary", null, "Other devices on the network (" + rest.length + ")"), h("p", { cls: "hint" }, "They do not look like phones. If one is, give it a number."), h("div", { cls: "founds" }, rest.map(phoneKey)))];
  }, check: () => {
    const all_ = wanted(), twice = all_.find((p, i) => all_.findIndex((x) => x.number === p.number) < i), bad = all_.find((p) => !/^\d{1,12}$/.test(p.number)), there = all_.find((p) => D.extensions.some((e) => e.number === p.number && e.mac));
    if (bad) throw new Error("“" + bad.number + "” is not a number to dial: use digits only.");
    if (twice) throw new Error("Two phones have the number " + twice.number + ".");
    if (there) throw new Error("The number " + there.number + " has a phone already.");
  } },
  { title: "Look it over", about: "Nothing has been made yet.", draw: () => {
    const plan = setup.found.extension_plan, first = Number(setup.series), free = Array.from({ length: setup.count }, (_, i) => String(first + i)).filter((n) => !D.extensions.some((e) => e.number === n));
    setup.free = free;
    const series = choice(setup.series, plan.series_options.map((o) => [o, "from " + o])); series.id = "setup-series"; series.onchange = () => { setup.series = series.value; paintSetup(); };
    const more = wanted().filter((p) => !free.includes(p.number) && !D.extensions.some((e) => e.number === p.number)).length;
    return [h("div", { cls: "changes" }, row({ title: free.length + more === 1 ? "1 number is added" : free.length + more + " numbers are added", sub: free.length ? free.slice(0, 6).join(", ") + (free.length > 6 ? " … " + free[free.length - 1] : "") : null }),
      row({ title: wanted().length === 1 ? "1 phone gets its number" : wanted().length + " phones get their number", sub: wanted().map((p) => p.number + (p.name ? " " + p.name : "")).join(", ") || "None now. Others follow when they turn up." })),
    setup.count > 0 && h("div", { cls: "option" }, h("label", { for: "setup-series" }, "Numbers start"), h("p", null, "Three digits are quick to dial; more leave room to grow."), h("div", { cls: "short" }, series))];
  }, next: "Create them", check: async () => {
    const s = setup;
    if (s.free.length || wanted().length) s.made = await api("POST", "/onboarding/apply", { environment: s.place, devices: s.count, series_start: s.series, bindings: wanted().map((p) => ({ mac: p.mac, number: p.number, display_name: p.name.trim() || null })), auto_bind: false });
    await need("extensions", "routes");
  } },
  { title: "Connect the phones", about: "The numbers are there. Now the phones have to learn that this box is theirs.", draw: () => {
    const s = setup, g = s.found.provisioning, said = h("div", { cls: "help", role: "status" });
    const code = (lines) => h("pre", null, lines.join("\n"));
    const secure = tick("Use encrypted addresses", s.tls); secure.box.onchange = () => { s.tls = secure.box.checked; look().then(paintSetup, (e) => toast(e.message, true)); };
    return [
      h("div", { cls: "option" }, h("b", null, "1. Tell your router"), h("p", null, "In your router's DHCP settings, set option 66 (also called “TFTP server” or “provisioning server”) to this address. Every phone then finds its settings by itself, also ones you buy later."), h("pre", null, setupAddress(g))),
      h("div", { cls: "option" }, h("b", null, "2. Restart the phones"), h("p", null, "Pull their plug for a moment, or let this box ask them to. A phone that has never been used with it may not listen; then pull the plug."), h("button", { type: "button", onclick: async (ev) => {
        const b = ev.target; b.disabled = true; said.textContent = "Asking…";
        try { const r = await api("POST", "/onboarding/reboot", { interface: s.network || null, targets: s.phones.filter((p) => p.ip && (p.likely || p.number || p.has)).map((p) => ({ ip: p.ip, number: p.number || p.has || null })) }); said.textContent = r.attempted ? "Asked " + r.sent + " of " + r.attempted + " phones. They need a minute or two." : "No phones were found on this network. Connect them and look again."; }
        catch (e) { said.textContent = "That did not work: " + e.message; }
        b.disabled = false;
      } }, "Ask them to restart"), said),
      h("div", { cls: "option" }, h("b", null, "No access to the router?"), h("p", null, "Type the same address into the phone's own web page, under “Auto provision” or “Upgrade and provisioning”. Or use a browser instead of a phone: People & phones, “Connect”.")),
      h("details", null, h("summary", null, "For network administrators"), secure, h("p", { cls: "hint" }, g.tls_advice), h("h4", null, "DHCP (dnsmasq)"), code(g.dhcp_dnsmasq), h("h4", null, "DNS (BIND zone)"), code(g.dns_bind_zone), h("p", { cls: "hint" }, g.note)),
    ];
  }, next: "Done" },
];
/** The address phones fetch their settings from, out of the line for the DHCP server. */
const setupAddress = (g) => (g.dhcp_dnsmasq.join("\n").match(/https?:\/\/[^\s"',]+/) || [location.origin + "/provision/"])[0];

async function setupGo(to) {
  const s = setup, step = SETUP[s.at];
  s.wrong = "";
  try { if (to > s.at && step.check) await step.check(); } catch (e) { s.wrong = e.message; return paintSetup(); }
  if (to >= SETUP.length) { setup = null; location.hash = "#now"; return; }
  s.at = to;
  paintSetup(); scrollTo(0, 0);
  s.node.querySelector("h2").focus();
}
function paintSetup() {
  const s = setup;
  if (!s) return;
  const step = SETUP[s.at], had = document.activeElement && document.activeElement.id;
  const next = h("button", { type: "button", cls: "primary", id: "setup-next", onclick: async () => { next.disabled = true; await setupGo(s.at + 1); next.disabled = false; } }, step.next || "Next");
  s.node.replaceChildren(
    h("ol", { cls: "steps", "aria-label": "Steps" }, SETUP.map((x, i) => h("li", { cls: i === s.at ? "on" : i < s.at ? "done" : null }, h("button", { type: "button", disabled: i > s.at || s.made, "aria-current": i === s.at ? "step" : null, onclick: () => setupGo(i) }, x.title)))),
    h("section", { cls: "page" }, h("h2", { tabindex: "-1" }, step.title), h("p", { cls: "hint" }, step.about), step.draw(), s.wrong && h("div", { cls: "problem", role: "alert" }, s.wrong),
      h("div", { cls: "formacts" }, h("span", { style: "flex:1" }), s.at > 0 && !s.made && h("button", { type: "button", onclick: () => setupGo(s.at - 1) }, "Back"), next)));
  const el = had && $(had);
  if (el && s.node.contains(el)) el.focus({ preventScroll: true });
}
async function setupTab() {
  if (setup && setup.org === org) return setup.node;
  await need("extensions", "routes");
  setup = { org, at: 0, place: null, count: D.extensions.length ? 0 : 10, series: null, tls: false, phones: [], node: h("div", { cls: "wizard" }) };
  paintSetup();
  return setup.node;
}

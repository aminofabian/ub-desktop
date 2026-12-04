// Kiosk Print Bridge window. Website names come from web pages: they are only
// ever written with textContent, never as HTML.
"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const STATUS_POLL_MS = 3000;
const PRINTER_KEY = "kpb.printer";

function el(tag, attrs, text) {
  const node = document.createElement(tag);
  Object.entries(attrs || {}).forEach(([k, v]) => node.setAttribute(k, v));
  if (text != null) node.textContent = text;
  return node;
}

function siteLabel(origin) {
  return String(origin).replace(/^https:\/\//, "");
}

function when(ms) {
  return new Date(ms).toLocaleString("en-KE", {
    dateStyle: "medium",
    timeStyle: "short",
    timeZone: "Africa/Nairobi",
  });
}

function errorText(e) {
  return typeof e === "string" ? e : (e && e.message) || "Something went wrong.";
}

// --- Status -------------------------------------------------------------

const OWNER_TEXT = {
  "kiosk-desktop":
    "Kiosk POS is running on this PC and already handles printing for the till. You can quit this app.",
  "old-helper":
    "The Till Print Bridge you downloaded is running on this PC and handles printing for the till. This app stands by and takes over if that one stops.",
  "kiosk-print-bridge": "Kiosk Print Bridge is already running for another Windows user on this PC.",
  unknown: "Another program is using port 19500, so the till cannot reach this app.",
};

async function refreshStatus() {
  let s;
  try {
    s = await invoke("status");
  } catch (e) {
    return;
  }
  const status = $("status");
  const detail = $("status-detail");
  status.classList.remove("ok", "warn");
  if (s.state === "ready") {
    status.textContent = "Ready — the Kiosk till on this PC can print.";
    status.classList.add("ok");
    const bits = [];
    if (s.savedPrinter) bits.push(`Receipt printer: ${s.savedPrinter}`);
    if (!s.printEngine) bits.push("The Windows print engine is missing from this install — reinstall from the Microsoft Store.");
    detail.textContent = bits.join(" · ");
    detail.hidden = bits.length === 0;
  } else if (s.owner === "kiosk-desktop" || s.owner === "old-helper") {
    // Another Kiosk helper serves the till; this app is a stand-by, not a fault.
    status.textContent = "Standing by — printing already works on this PC.";
    status.classList.add("ok");
    detail.textContent = OWNER_TEXT[s.owner];
    detail.hidden = false;
  } else {
    status.textContent = s.state === "starting" ? "Waiting for port 19500…" : "Not running";
    status.classList.add("warn");
    detail.textContent = OWNER_TEXT[s.owner] || s.message || OWNER_TEXT.unknown;
    detail.hidden = false;
  }
  $("version").textContent = `Version ${s.version}`;
  if (s.savedPrinter && !$("printer").value) {
    ensureOption(s.savedPrinter);
    $("printer").value = localStorage.getItem(PRINTER_KEY) || s.savedPrinter;
  }
}

// --- Websites -----------------------------------------------------------

function renderSites(lists) {
  const pending = $("pending");
  pending.replaceChildren();
  for (const p of lists.pending) {
    const li = el("li");
    const text = el("div");
    text.append(el("div", { class: "site" }, siteLabel(p.origin)));
    const times = p.requests > 1 ? ` · ${p.requests} times` : "";
    text.append(el("div", { class: "muted small" }, `Last tried ${when(p.lastSeen)}${times}`));
    const actions = el("div", { class: "actions" });
    const allow = el("button", { type: "button" }, "Allow");
    allow.addEventListener("click", () => siteAction("allow_site", p.origin, allow));
    const deny = el("button", { type: "button", class: "secondary" }, "Don't allow");
    deny.addEventListener("click", () => siteAction("dismiss_site", p.origin, deny));
    actions.append(allow, deny);
    li.append(text, actions);
    pending.append(li);
  }
  $("pending-section").hidden = lists.pending.length === 0;

  const approved = $("approved");
  approved.replaceChildren();
  for (const a of lists.approved) {
    const li = el("li");
    const text = el("div");
    text.append(el("div", { class: "site" }, siteLabel(a.origin)));
    text.append(el("div", { class: "muted small" }, `Allowed ${when(a.approvedAt)}`));
    const remove = el("button", { type: "button", class: "secondary" }, "Remove");
    // Two steps instead of a dialog: the first click asks, the second removes.
    remove.addEventListener("click", () => {
      if (remove.dataset.armed === "1") {
        void siteAction("remove_site", a.origin, remove);
        return;
      }
      remove.dataset.armed = "1";
      remove.textContent = "Click again to remove";
      setTimeout(() => {
        remove.dataset.armed = "";
        remove.textContent = "Remove";
      }, 4000);
    });
    li.append(text, el("div", { class: "actions" }));
    li.lastChild.append(remove);
    approved.append(li);
  }
  $("approved-empty").hidden = lists.approved.length > 0;
}

async function siteAction(command, origin, button) {
  if (button) button.disabled = true;
  try {
    renderSites(await invoke(command, { origin }));
  } catch (e) {
    showSiteError(errorText(e));
  } finally {
    if (button) button.disabled = false;
  }
}

function showSiteError(text) {
  const err = $("site-error");
  err.textContent = text;
  err.hidden = !text;
}

/** `shop.example.co.ke` or a pasted link → `https://host[:port]`. The bridge has the final say. */
function toOrigin(raw) {
  const text = raw.trim();
  if (!text) return null;
  if (/^http:\/\//i.test(text)) return { error: "Only secure (https) addresses can be allowed." };
  try {
    const url = new URL(/^https:\/\//i.test(text) ? text : `https://${text}`);
    return { origin: `https://${url.hostname}${url.port ? `:${url.port}` : ""}` };
  } catch {
    return { error: "That does not look like a web address." };
  }
}

$("add-site").addEventListener("submit", async (event) => {
  event.preventDefault();
  const parsed = toOrigin($("site-input").value);
  if (!parsed) return;
  if (parsed.error) {
    showSiteError(parsed.error);
    return;
  }
  showSiteError("");
  try {
    renderSites(await invoke("allow_site", { origin: parsed.origin }));
    $("site-input").value = "";
  } catch (e) {
    showSiteError(errorText(e));
  }
});
$("site-input").addEventListener("input", () => showSiteError(""));

// --- Printer ------------------------------------------------------------

function ensureOption(name) {
  const select = $("printer");
  if ([...select.options].some((o) => o.value === name)) return;
  select.append(el("option", { value: name }, name));
}

function printerMsg(text, isError) {
  const msg = $("printer-msg");
  msg.textContent = text;
  msg.classList.toggle("error", Boolean(isError));
}

$("detect").addEventListener("click", async () => {
  const button = $("detect");
  button.disabled = true;
  printerMsg("Looking for printers…");
  try {
    const list = await invoke("printers");
    const select = $("printer");
    select.replaceChildren();
    const printers = list.printers || [];
    if (printers.length === 0) {
      select.append(el("option", { value: "" }, "No printers found"));
      printerMsg("No printers found. Plug in the receipt printer, wait a moment, then Detect again.", true);
      return;
    }
    for (const p of printers) {
      select.append(el("option", { value: p.name }, p.likelyThermal ? `${p.name} (receipt printer)` : p.name));
    }
    select.value = localStorage.getItem(PRINTER_KEY) || list.suggested || printers[0].name;
    printerMsg(`${printers.length} printer${printers.length === 1 ? "" : "s"} found.`);
  } catch (e) {
    printerMsg(errorText(e), true);
  } finally {
    button.disabled = false;
  }
});

$("printer").addEventListener("change", () => localStorage.setItem(PRINTER_KEY, $("printer").value));

async function printerJob(command, done) {
  const printer = $("printer").value;
  if (!printer) {
    printerMsg("Detect and choose a printer first.", true);
    return;
  }
  const buttons = [$("test-print"), $("drawer")];
  buttons.forEach((b) => (b.disabled = true));
  try {
    await invoke(command, { printer });
    printerMsg(done);
  } catch (e) {
    printerMsg(errorText(e), true);
  } finally {
    buttons.forEach((b) => (b.disabled = false));
  }
}

$("test-print").addEventListener("click", () => printerJob("test_print", "Test receipt sent."));
$("drawer").addEventListener("click", () => printerJob("open_drawer", "Drawer signal sent."));

$("logs").addEventListener("click", () => void invoke("open_log_folder").catch(() => {}));

// --- Start --------------------------------------------------------------

async function start() {
  await refreshStatus();
  renderSites(await invoke("sites"));
  await listen("sites-changed", (event) => renderSites(event.payload));
  setInterval(() => {
    if (!document.hidden) void refreshStatus();
  }, STATUS_POLL_MS);
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) {
      void refreshStatus();
      void invoke("sites").then(renderSites);
    }
  });
}

void start();

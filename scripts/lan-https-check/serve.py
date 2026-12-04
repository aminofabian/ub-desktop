#!/usr/bin/env python3
"""Device check server for ADR 0076. Run make-certs.sh first.

  http://<ip>:8080/      setup page: download the test CA, links to the checks
  https://<name>:8443/   good certificate: secure context + service worker test
  https://<ip>:8444/     bad certificate (outside the Name Constraints):
                         if a device opens it, that device does NOT enforce them

Serves an explicit list of files only (never the private keys in ./out).
Stop with Ctrl-C.
"""

import html
import http.server
import ssl
import subprocess
import sys
import threading
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUT = HERE / "out"
SETUP_PORT, GOOD_PORT, BAD_PORT = 8080, 8443, 8444

try:
    LABEL, IP = (OUT / "target").read_text().split()
except FileNotFoundError:
    sys.exit("Run ./make-certs.sh first.")
HOST = f"{LABEL}.local"
FINGERPRINT = subprocess.run(
    ["openssl", "x509", "-in", str(OUT / "ca.crt"), "-noout", "-fingerprint", "-sha256"],
    capture_output=True, text=True, check=True,
).stdout.strip().split("=", 1)[1]

SETUP_PAGE = f"""<!doctype html><meta name=viewport content="width=device-width,initial-scale=1">
<title>Kiosk till HTTPS check</title>
<style>body{{font:16px/1.5 system-ui,sans-serif;max-width:40em;margin:1em auto;padding:0 1em}}
code{{word-break:break-all}} li{{margin:.4em 0}}</style>
<h1>Kiosk till HTTPS check</h1>
<p>Test only. Remove the certificate from this device when you're done.</p>
<h2>1. Install the test certificate</h2>
<ul>
<li><b>iPad / iPhone:</b> <a href="/ca.mobileconfig">download the profile</a> in Safari →
 Settings → <i>Profile Downloaded</i> → Install → then Settings › General › About ›
 <i>Certificate Trust Settings</i> → turn on <i>Kiosk till CA (device check)</i>.</li>
<li><b>Android:</b> <a href="/ca.crt">download ca.crt</a>, then Settings › Security ›
 <i>Install a certificate › CA certificate</i> and pick the file (the exact menu varies).</li>
<li><b>Windows / Mac:</b> <a href="/ca.crt">download ca.crt</a>, open it and trust it for websites.</li>
</ul>
<p>Fingerprint (SHA-256) to compare on the device:<br><code>{FINGERPRINT}</code></p>
<h2>2. Run the checks</h2>
<ol>
<li>By name: <a href="https://{HOST}:{GOOD_PORT}/">https://{HOST}:{GOOD_PORT}/</a>
 — expect the page to open with <b>no warning</b>.</li>
<li>By number: <a href="https://{IP}:{GOOD_PORT}/">https://{IP}:{GOOD_PORT}/</a>
 — same expectation (Android devices that can't open .local names).</li>
<li>Restriction check: <a href="https://{IP}:{BAD_PORT}/">https://{IP}:{BAD_PORT}/</a>
 — expect a <b>certificate error</b>. If this page opens normally, the device does
 not enforce the certificate's restriction: write that down.</li>
</ol>
"""

TEST_PAGE = """<!doctype html><meta name=viewport content="width=device-width,initial-scale=1">
<title>Kiosk till HTTPS check — good</title>
<style>body{font:16px/1.5 system-ui,sans-serif;max-width:40em;margin:1em auto;padding:0 1em}
td{padding:.2em .6em;border-bottom:1px solid #ddd} .ok{color:#176b2c} .no{color:#a3261b}</style>
<h1>HTTPS check: certificate accepted</h1>
<table id=t></table>
<h2>Offline reload</h2>
<ol><li>Wait until <i>Service worker</i> says <b>controlling this page</b> (reload once if needed).</li>
<li>Stop the check server on the computer (Ctrl-C), or turn off this device's Wi-Fi.</li>
<li>Reload this page. Expect it to load again with <i>Loaded from</i> = <b>offline cache</b>.</li></ol>
<script>
var rows = [];
function row(k, v, ok) {
  rows.push('<tr><td>' + k + '</td><td class="' + (ok === undefined ? '' : ok ? 'ok' : 'no') + '">' + v + '</td></tr>');
  document.getElementById('t').innerHTML = rows.join('');
}
row('Address', location.host);
row('Secure context', String(window.isSecureContext), window.isSecureContext);
row('Loaded from', window.__fromCache ? 'offline cache' : 'network');
row('Browser', navigator.userAgent);
if (!('serviceWorker' in navigator)) {
  row('Service worker', 'not available', false);
} else {
  navigator.serviceWorker.register('/sw.js').then(function () {
    return navigator.serviceWorker.ready;
  }).then(function () {
    row('Service worker', navigator.serviceWorker.controller ? 'controlling this page' : 'installed; reload once', !!navigator.serviceWorker.controller);
  }).catch(function (e) { row('Service worker', 'failed: ' + e, false); });
}
</script>
"""

# Network first, cache fallback; marks pages served from the cache.
SERVICE_WORKER = """
var CACHE = 'kiosk-lan-check-v1';
self.addEventListener('install', function (e) {
  e.waitUntil(caches.open(CACHE).then(function (c) { return c.addAll(['/']); }));
  self.skipWaiting();
});
self.addEventListener('activate', function (e) { e.waitUntil(self.clients.claim()); });
self.addEventListener('fetch', function (e) {
  if (e.request.method !== 'GET') return;
  e.respondWith(fetch(e.request).then(function (r) {
    var copy = r.clone();
    caches.open(CACHE).then(function (c) { c.put(e.request, copy); });
    return r;
  }).catch(function () {
    return caches.match(e.request, { ignoreSearch: true }).then(function (r) {
      if (!r || !(r.headers.get('content-type') || '').startsWith('text/html')) return r;
      return r.text().then(function (body) {
        return new Response(body.replace('<script>', '<script>window.__fromCache=true;'),
          { headers: { 'content-type': 'text/html; charset=utf-8' } });
      });
    });
  }));
});
"""

BAD_PAGE = """<!doctype html><meta name=viewport content="width=device-width,initial-scale=1">
<title>Restriction NOT enforced</title>
<h1 style="color:#a3261b">This device does not enforce the certificate restriction</h1>
<p>This page uses a certificate for <code>kiosk-check.example</code>, which the test CA is not
allowed to vouch for. A device that enforces Name Constraints refuses to open it.
Write down the device and browser:</p><p id=ua></p>
<script>document.getElementById('ua').textContent = navigator.userAgent;</script>
"""


def handler(routes):
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            path = self.path.split("?", 1)[0]
            route = routes.get(path)
            if route is None:
                self.send_error(404)
                return
            ctype, body = route
            data = body() if callable(body) else body
            if isinstance(data, str):
                data = data.encode()
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store" if path != "/sw.js" else "no-cache")
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, fmt, *args):
            sys.stderr.write(f"[{self.server.server_port}] {self.address_string()} {fmt % args}\n")

    return Handler


def read(name):
    return lambda: (OUT / name).read_bytes()


def start(port, routes, cert=None):
    server = http.server.ThreadingHTTPServer(("0.0.0.0", port), handler(routes))
    if cert:
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(OUT / f"{cert}.crt", OUT / f"{cert}.key")
        server.socket = ctx.wrap_socket(server.socket, server_side=True)
    threading.Thread(target=server.serve_forever, daemon=True).start()


def main():
    start(SETUP_PORT, {
        "/": ("text/html; charset=utf-8", SETUP_PAGE),
        "/ca.crt": ("application/x-x509-ca-cert", read("ca.der")),
        "/ca.mobileconfig": ("application/x-apple-aspen-config", read("ca.mobileconfig")),
    })
    start(GOOD_PORT, {
        "/": ("text/html; charset=utf-8", TEST_PAGE),
        "/sw.js": ("text/javascript; charset=utf-8", SERVICE_WORKER),
    }, cert="good")
    start(BAD_PORT, {"/": ("text/html; charset=utf-8", BAD_PAGE)}, cert="bad")
    print(f"On the device, open  http://{IP}:{SETUP_PORT}/   (or http://{HOST}:{SETUP_PORT}/)")
    print(f"CA fingerprint: {html.escape(FINGERPRINT)}")
    print("Ctrl-C to stop.")
    try:
        threading.Event().wait()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()

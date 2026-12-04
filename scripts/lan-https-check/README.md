# LAN HTTPS device check (ADR 0076)

Checks, on real tablets and PCs, the assumptions ADR 0076 rests on before the
shop-local certificate authority is built:

1. the device accepts a certificate from a private CA it was told to trust, by
   `.local` name and by IP;
2. the browser treats that page as a **secure context** and runs a **service
   worker**, so the page **reloads offline**;
3. the device **enforces Name Constraints**: a certificate for a public name
   from the same CA is refused.

```bash
./make-certs.sh          # 30-day test CA + certificates in ./out (git-ignored)
python3 serve.py         # setup page on :8080, checks on :8443 and :8444
```

On each device, open `http://<this-computer's-ip>:8080/` and follow the page.
Record the results in ADR 0076 › Device results. **Remove the test
certificate from every device afterwards** (iPad: Settings › General › VPN &
Device Management; Android: Settings › Security › Trusted credentials › User).

The server only serves the listed files; the private keys in `out/` never
leave this computer. Nothing here is used by the app.

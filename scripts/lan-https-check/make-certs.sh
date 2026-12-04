#!/usr/bin/env bash
# Device check kit for ADR 0076 (LAN tills get HTTPS from a shop-local CA).
#
# Makes a throwaway test CA restricted by X.509 Name Constraints to `.local`
# and the private IPv4 ranges, plus two server certificates signed by it:
#   good.crt — <label>.local + the LAN IP: inside the constraints, must work.
#   bad.crt  — kiosk-check.example + the LAN IP: outside them. A device that
#              loads the page on :8444 does NOT enforce Name Constraints.
# and ca.mobileconfig for iPadOS/iOS.
#
# Everything is valid for 30 days and lives in ./out. This is a test CA:
# remove it from every device when the checks are done.
#
# Usage: ./make-certs.sh [label] [lan-ip]
#   label   defaults to this Mac's LocalHostName, lowercased (→ <label>.local)
#   lan-ip  defaults to the first private IPv4 found
set -euo pipefail

cd "$(dirname "$0")"
OUT=out
LABEL="${1:-$(scutil --get LocalHostName 2>/dev/null | tr 'A-Z' 'a-z' || hostname -s)}"
IP="${2:-$(ifconfig 2>/dev/null | awk '/inet (192\.168|10\.|172\.(1[6-9]|2[0-9]|3[01])\.)/ {print $2; exit}')}"
if [[ -z "$IP" ]]; then
  echo "No private IPv4 found; pass one: $0 <label> <lan-ip>" >&2
  exit 1
fi
DAYS=30

rm -rf "$OUT"
mkdir -p "$OUT"
umask 077

# --- CA ---------------------------------------------------------------------
cat > "$OUT/ca.ext" <<EOF
basicConstraints = critical, CA:TRUE, pathlen:0
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
nameConstraints = critical, permitted;DNS:local, permitted;IP:10.0.0.0/255.0.0.0, permitted;IP:172.16.0.0/255.240.0.0, permitted;IP:192.168.0.0/255.255.0.0
EOF
openssl ecparam -name prime256v1 -genkey -noout -out "$OUT/ca.key"
openssl req -new -key "$OUT/ca.key" -subj "/CN=Kiosk till CA - device check (delete after testing)" -out "$OUT/ca.csr"
openssl x509 -req -in "$OUT/ca.csr" -signkey "$OUT/ca.key" -days "$DAYS" -sha256 \
  -extfile "$OUT/ca.ext" -out "$OUT/ca.crt"

# --- server certificates ----------------------------------------------------
leaf() { # name, SAN list
  local name="$1" san="$2"
  cat > "$OUT/$name.ext" <<EOF
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = serverAuth
subjectAltName = $san
authorityKeyIdentifier = keyid
EOF
  openssl ecparam -name prime256v1 -genkey -noout -out "$OUT/$name.key"
  openssl req -new -key "$OUT/$name.key" -subj "/CN=$name" -out "$OUT/$name.csr"
  openssl x509 -req -in "$OUT/$name.csr" -CA "$OUT/ca.crt" -CAkey "$OUT/ca.key" -CAcreateserial \
    -days "$DAYS" -sha256 -extfile "$OUT/$name.ext" -out "$OUT/$name.crt"
}
leaf good "DNS:$LABEL.local, IP:$IP"
leaf bad "DNS:kiosk-check.example, IP:$IP"

# --- iPadOS / iOS profile ---------------------------------------------------
openssl x509 -in "$OUT/ca.crt" -outform der -out "$OUT/ca.der"
UUID1=$(uuidgen); UUID2=$(uuidgen)
CA_B64=$(base64 < "$OUT/ca.der" | tr -d '\n')
cat > "$OUT/ca.mobileconfig" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>PayloadContent</key>
  <array>
    <dict>
      <key>PayloadCertificateFileName</key><string>kiosk-till-ca-check.cer</string>
      <key>PayloadContent</key><data>$CA_B64</data>
      <key>PayloadDescription</key><string>Test certificate for the Kiosk till HTTPS check.</string>
      <key>PayloadDisplayName</key><string>Kiosk till CA (device check)</string>
      <key>PayloadIdentifier</key><string>ke.kiosk.lan-check.ca.$UUID1</string>
      <key>PayloadType</key><string>com.apple.security.root</string>
      <key>PayloadUUID</key><string>$UUID1</string>
      <key>PayloadVersion</key><integer>1</integer>
    </dict>
  </array>
  <key>PayloadDisplayName</key><string>Kiosk till HTTPS check (delete after testing)</string>
  <key>PayloadIdentifier</key><string>ke.kiosk.lan-check.$UUID2</string>
  <key>PayloadRemovalDisallowed</key><false/>
  <key>PayloadType</key><string>Configuration</string>
  <key>PayloadUUID</key><string>$UUID2</string>
  <key>PayloadVersion</key><integer>1</integer>
</dict>
</plist>
EOF

rm -f "$OUT"/*.csr "$OUT"/*.ext "$OUT"/*.srl
chmod 644 "$OUT"/*.crt "$OUT/ca.der" "$OUT/ca.mobileconfig"
printf '%s\n%s\n' "$LABEL" "$IP" > "$OUT/target"
chmod 644 "$OUT/target"

echo "Made a 30-day test CA in $(pwd)/$OUT for $LABEL.local / $IP"
echo "CA SHA-256 fingerprint (compare on the device):"
openssl x509 -in "$OUT/ca.crt" -noout -fingerprint -sha256 | sed 's/^.*=//'

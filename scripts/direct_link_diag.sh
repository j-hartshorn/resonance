#!/usr/bin/env bash
# Usage, from the repo root: scripts/direct_link_diag.sh mint|join <peer-tailscale-ip>
set -u

ROLE=${1:-}
PEER=${2:-}
if [[ "$ROLE" != mint && "$ROLE" != join ]] || [[ -z "$PEER" ]]; then
  echo "usage: $0 mint|join <peer-tailscale-ip>" >&2
  exit 2
fi
BIN="$PWD/target/release/resonance"
if [[ ! -x "$BIN" ]]; then
  echo "run from the repo root after 'cargo build --release'" >&2
  exit 2
fi
LINK=/tmp/resonance-link
if [[ "$ROLE" = join && ! -f "$LINK" ]]; then
  echo "save the link first: pbpaste > $LINK" >&2
  exit 2
fi

D=/tmp/resonance-diag-$ROLE
rm -rf "$D"
mkdir -p "$D"
say -o /tmp/me.wav --data-format=LEI16@48000 "testing one two three, testing one two three"

TS_IF=$(ifconfig | awk '/^[a-z]/{i=$1} /inet 100\./{sub(":","",i); print i}' | head -n1)

{
  echo "role: $ROLE peer: $PEER tailscale interface: ${TS_IF:-none}"
  git rev-parse HEAD
  git status --short
  sw_vers
  ifconfig
  netstat -rn -f inet
  tailscale status
  tailscale ping -c 3 "$PEER"
  for f in --getglobalstate --getblockall --getstealthmode; do
    /usr/libexec/ApplicationFirewall/socketfilterfw "$f"
  done
  /usr/libexec/ApplicationFirewall/socketfilterfw --getappblocked "$BIN"
} > "$D/env.txt" 2>&1

if [[ "$ROLE" = join ]]; then
  python3 -c 'import base64;u=open("/tmp/resonance-link").read().strip().split("/join/")[1];p=base64.urlsafe_b64decode(u+"="*(-len(u)%4));[print("endpoint", ".".join(map(str,p[2+6*i:6+6*i])), int.from_bytes(p[6+6*i:8+6*i],"big")) for i in range(p[1])]' \
    > "$D/link-endpoints.txt" 2>&1
fi

TCPDUMP=
if [[ -n "$TS_IF" ]]; then
  sudo -v
  sudo tcpdump -i "$TS_IF" -n -w "$D/traffic.pcap" host "$PEER" 2> "$D/tcpdump.txt" &
  TCPDUMP=$!
  sleep 1
else
  echo "no 100.x interface found; skipping packet capture" | tee -a "$D/env.txt"
fi

if [[ "$ROLE" = mint ]]; then
  echo "minting; send the contents of $LINK to your friend (e.g. pbcopy < $LINK)"
fi
"$BIN" --headless --source /tmp/me.wav --sink "$D/out.wav" \
  --events "$D/events.jsonl" "--$ROLE-link" "$LINK" 2> "$D/stderr.txt"
echo "exit $?" >> "$D/stderr.txt"
cat "$D/stderr.txt"

if [[ -n "$TCPDUMP" ]]; then
  sudo pkill -INT -f "tcpdump -i $TS_IF -n -w $D/traffic.pcap"
  wait "$TCPDUMP" 2>/dev/null
fi

ZIP=~/Desktop/resonance-diag-$ROLE.zip
rm -f "$ZIP"
(cd /tmp && zip -qr "$ZIP" "resonance-diag-$ROLE")
echo "wrote $ZIP"

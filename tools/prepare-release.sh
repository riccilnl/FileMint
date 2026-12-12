#!/bin/sh
set -eu
if [ "$#" -ne 4 ]; then
    printf '%s\n' "usage: $0 <linux-binary> <version> <commit-sha> <existing-ed25519-private-key.pem>" >&2
    exit 2
fi
binary=$1 version=$2 commit=$3 key=$4
test -f "$binary" && test -f "$key"
printf 'Prepare signed release %s for commit %s? Type yes: ' "$version" "$commit"
read -r answer
test "$answer" = yes
out=target/release-assets
mkdir -p "$out"
name=filemint-linux-x86_64-musl
cp "$binary" "$out/$name"
python3 - "$out/$name" "$version" "$commit" <<'PY2'
import hashlib,json,pathlib,sys
p=pathlib.Path(sys.argv[1]); data=p.read_bytes()
if data[:6]!=b"\x7fELF\x02\x01" or data[18:20]!=b"\x3e\x00":
    raise SystemExit("expected x86_64 Linux ELF")
if len(sys.argv[3])!=40 or any(c not in "0123456789abcdef" for c in sys.argv[3]):
    raise SystemExit("invalid commit")
m={"format":1,"version":sys.argv[2],"target":"x86_64-unknown-linux-musl","size":len(data),"sha256":hashlib.sha256(data).hexdigest(),"commit":sys.argv[3]}
p.with_name(p.name+".manifest.json").write_bytes(json.dumps(m,separators=(",",":")).encode())
PY2
openssl pkeyutl -sign -rawin -inkey "$key" -in "$out/$name.manifest.json" | openssl base64 -A > "$out/$name.sig"
printf '\nSigned release assets: %s\n' "$out"

#!/bin/sh
# Copies the .proto files from a zmk-config-rokibo_rev2 west workspace whose
# modules are at the revisions pinned by its manifest.
# usage: scripts/sync-proto.sh [zmk-config-rokibo_rev2]
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
config=${1:-$root/../zmk-config-rokibo_rev2}
workspace=$config/.zmk/dya-studio

# copy <repository> <revision> <path in repository> <destination>
copy() {
    mkdir -p "$(dirname "$root/proto/$4")"
    git -C "$workspace/$1" show "$2:$3" > "$root/proto/$4"
}

processor=zmk-module-runtime-input-processor
processor_rev=$(sed -n "/name: $processor\$/,/revision:/s/.*revision: *\([0-9a-f]*\).*/\1/p" "$config/config/west.yml")
messages=modules/msgs/zmk-studio-messages
messages_rev=$(git -C "$workspace/$messages" rev-parse HEAD)
git -C "$workspace/$processor" cat-file -e "$processor_rev^{commit}" 2>/dev/null ||
    { echo "Update the west workspace first: $processor $processor_rev is missing" >&2; exit 1; }

for name in studio meta core behaviors keymap custom; do
    copy "$messages" "$messages_rev" "proto/zmk/$name.proto" "zmk/$name.proto"
done
copy "$messages" "$messages_rev" LICENSE zmk/LICENSE
copy "$processor" "$processor_rev" proto/rokibo/trackball/trackball.proto rokibo/trackball.proto
copy "$processor" "$processor_rev" LICENSE rokibo/LICENSE

cat > "$root/proto/README.md" <<EOF
Copied by \`scripts/sync-proto.sh\`. Do not edit.

- \`zmk\`: https://github.com/cormoran/zmk-studio-messages $messages_rev
- \`rokibo\`: https://github.com/ihiroky/$processor $processor_rev
EOF

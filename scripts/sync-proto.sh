#!/bin/sh
# Copies the .proto files from a zmk-config-rokibo_rev2 west workspace whose
# modules are at the revisions pinned by its manifest. Needs a C compiler.
# usage: scripts/sync-proto.sh [zmk-config-rokibo_rev2]
# WORKSPACE sets another workspace, for example for a git worktree without one.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
config=${1:-$root/../zmk-config-rokibo_rev2}
workspace=${WORKSPACE:-$config/.zmk/dya-studio}

# copy <repository> <revision> <path in repository> <destination>
copy() {
    mkdir -p "$(dirname "$root/proto/$4")"
    git -C "$workspace/$1" show "$2:$3" > "$root/proto/$4"
}

# pinned <repository>
pinned() {
    rev=$(sed -n "/name: $1\$/,/revision:/s/.*revision: *\([0-9a-f]*\).*/\1/p" "$config/config/west.yml")
    git -C "$workspace/$1" cat-file -e "$rev^{commit}" 2>/dev/null ||
        { echo "Update the west workspace first: $1 $rev is missing" >&2; exit 1; }
    echo "$rev"
}

processor=zmk-module-runtime-input-processor
processor_rev=$(pinned "$processor")
behaviors=zmk-module-runtime-behaviors
behaviors_rev=$(pinned "$behaviors")
sensor=zmk-driver-pmw3610-with-custom-studio-rpc
sensor_rev=$(pinned "$sensor")
touchpad=zmk-module-virtual-touchpad
touchpad_rev=$(pinned "$touchpad")
combo=zmk-feature-runtime-combo
combo_rev=$(pinned "$combo")
macro=zmk-feature-runtime-macro
macro_rev=$(pinned "$macro")
ble=zmk-module-ble-management
ble_rev=$(pinned "$ble")
config_rev=$(git -C "$config" rev-parse HEAD)
zmk_rev=$(git -C "$workspace/zmk" rev-parse HEAD)
messages=modules/msgs/zmk-studio-messages
messages_rev=$(git -C "$workspace/$messages" rev-parse HEAD)

for name in studio meta core behaviors keymap custom; do
    copy "$messages" "$messages_rev" "proto/zmk/$name.proto" "zmk/$name.proto"
done
copy "$messages" "$messages_rev" LICENSE zmk/LICENSE
copy "$processor" "$processor_rev" proto/rokibo/trackball/trackball.proto rokibo/trackball.proto
copy "$processor" "$processor_rev" LICENSE rokibo/LICENSE
git -C "$config" show "$config_rev:proto/rokibo/display/display.proto" > "$root/proto/rokibo/display.proto"
copy "$behaviors" "$behaviors_rev" proto/ihiroky/runtime_behaviors/runtime_behaviors.proto ihiroky/runtime_behaviors.proto
copy "$behaviors" "$behaviors_rev" LICENSE ihiroky/LICENSE
copy "$touchpad" "$touchpad_rev" proto/ihiroky/virtual_touchpad/virtual_touchpad.proto ihiroky/virtual_touchpad.proto
copy "$sensor" "$sensor_rev" proto/cormoran/pmw3610/pmw3610.proto cormoran/pmw3610.proto
copy "$combo" "$combo_rev" proto/cormoran/runtime_combo/runtime_combo.proto cormoran/runtime_combo.proto
copy "$macro" "$macro_rev" proto/cormoran/runtime_macro/runtime_macro.proto cormoran/runtime_macro.proto
copy "$ble" "$ble_rev" proto/zmk/ble_management/ble_management.proto cormoran/ble_management.proto
# All cormoran modules have the same license text.
copy "$sensor" "$sensor_rev" LICENSE cormoran/LICENSE

# The names of the keys that ZMK does not call deprecated, as "<name> <usage>" in the order of its keys.h.
include=$workspace/zmk/app/include
names=$(grep -v DEPRECATED "$include/dt-bindings/zmk/keys.h" | sed -n 's/^#define \([A-Z][A-Z0-9_]*\) .*/\1/p')
{
    echo '#include <dt-bindings/zmk/keys.h>'
    for name in $names; do echo "\"$name\" $name"; done
} | cc -E -P -I"$include" - | sed -n 's/^"\([A-Z0-9_]*\)" *\(.*\)$/\1 \2/p' |
    while read -r name expression; do
        usage=$(($expression))
        [ "$usage" -gt 0 ] && printf '%s 0x%x\n' "$name" "$usage"
    done > "$root/proto/zmk/keys.txt"

cat > "$root/proto/README.md" <<EOF
Copied by \`scripts/sync-proto.sh\`. Do not edit.

- \`zmk\`: https://github.com/cormoran/zmk-studio-messages $messages_rev
- \`zmk/keys.txt\`: \`keys.h\` of ZMK $zmk_rev
- \`rokibo/trackball.proto\`: https://github.com/ihiroky/$processor $processor_rev
- \`rokibo/display.proto\`: https://github.com/ihiroky/zmk-config-rokibo_rev2 $config_rev
- \`ihiroky/runtime_behaviors.proto\`: https://github.com/ihiroky/$behaviors $behaviors_rev
- \`ihiroky/virtual_touchpad.proto\`: https://github.com/ihiroky/$touchpad $touchpad_rev
- \`cormoran/pmw3610.proto\`: https://github.com/ihiroky/$sensor $sensor_rev
- \`cormoran/runtime_combo.proto\`: https://github.com/ihiroky/$combo $combo_rev
- \`cormoran/runtime_macro.proto\`: https://github.com/ihiroky/$macro $macro_rev
- \`cormoran/ble_management.proto\`: https://github.com/ihiroky/$ble $ble_rev
EOF

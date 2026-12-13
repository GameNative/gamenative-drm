#!/system/bin/sh
# npu-disable.sh — switch the Odin 3 Hexagon NPU (CDSP) off after a game session.
#
# Run as root through the vendor pservice binder, one line of output:
#   NPU off state=offline
#   NPU off state=absent             (module never loaded this boot — nothing to do)
#
# The module itself stays loaded: it cannot be reloaded in the same boot (a second
# insmod fails with EIO while the platform device it registered is still there), so
# `rmmod` would leave the DSP unusable until the next reboot. `stop` on the remoteproc
# state file is what actually releases the DSP: the state goes offline and fastrpc
# removes /dev/fastrpc-cdsp.
set -u

RPROC_NAME=32300000.remoteproc-cdsp

say() { code=$1; shift; echo "NPU $*"; exit "$code"; }

rpdir() {
    for r in /sys/class/remoteproc/remoteproc*; do
        [ -e "$r/name" ] || continue
        [ "$(cat "$r/name" 2>/dev/null)" = "$RPROC_NAME" ] && echo "$r"
    done
}
state() {
    d=$(rpdir)
    [ -n "$d" ] || { echo absent; return; }
    cat "$d/state" 2>/dev/null || echo unknown
}

# The helper holds the DSP open; it goes first so the stop below does not wait on it.
stop vendor.cdsprpcd 2>/dev/null

st=$(state)
case "$st" in
    running)
        d=$(rpdir)
        echo stop > "$d/state" 2>/dev/null
        i=0
        while [ "$i" -lt 40 ]; do
            [ "$(state)" = offline ] && break
            sleep 0.1
            i=$((i + 1))
        done
        ;;
    absent|offline|stopped) ;;
    *) say 1 "fail state=$st" ;;
esac

say 0 "off state=$(state)"

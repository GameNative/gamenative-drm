#!/system/bin/sh
# npu-disable.sh — switch the handheld's Hexagon NPU (CDSP) off after a game session.
#
# Run as root through the vendor pservice binder, one line of output:
#   NPU off state=offline module=unloaded
#   NPU off state=absent module=unloaded    (never brought up this boot — nothing to do)
#
# Two steps, in this order. `stop` on the remoteproc state file releases the DSP: the
# state goes offline and fastrpc removes /dev/fastrpc-cdsp. Then the module is unloaded,
# because creating the platform device is all it was ever needed for, and it has no
# business staying resident after the session that asked for it.
#
# What the unload does not do is give the device back. The platform device stays
# registered and owned by the stock remoteproc driver, so a second insmod in the same
# boot fails with EIO (the node already exists) — and never needs to succeed again,
# because `start` on the state file brings the DSP up without us. Measured on the Odin 3:
# stop -> rmmod rc=0 -> state=start -> running, /dev/fastrpc-cdsp present, compute-cb@0..12
# re-registered by the stock driver.
#
# This is also where anything the enable script left behind is collected: the staged
# module copy under /data/local/tmp, and panic_on_oops if a session died before the
# enable script could put it back.
set -u

RPROC_NAME=32300000.remoteproc-cdsp
MODULE=enable_cdsp_kcfi
TMP=/data/local/tmp/neuralscale-npu
PANIC_FILE="$TMP/panic_old"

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

# Creating the device was the module's only job, so it goes now that the session is over.
# The device it registered stays behind, which is what lets `start` work without it.
rmmod "$MODULE" 2>/dev/null

# An enable run that was killed before its trap fired leaves both of these behind.
if [ -f "$PANIC_FILE" ]; then
    v=$(cat "$PANIC_FILE" 2>/dev/null)
    [ -n "$v" ] && echo "$v" > /proc/sys/kernel/panic_on_oops 2>/dev/null
fi
rm -f "$PANIC_FILE" "$TMP/module.ko" 2>/dev/null
rmdir "$TMP" 2>/dev/null

say 0 "off state=$(state) module=$(grep -q "^$MODULE " /proc/modules && echo loaded || echo unloaded)"

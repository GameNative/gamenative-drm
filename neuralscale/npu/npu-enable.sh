#!/system/bin/sh
# npu-enable.sh — switch the handheld's Hexagon NPU (CDSP) on for a game session.
#
# Run as root through the vendor pservice binder (the same unrooted channel the power
# driver uses), one line of output:
#   NPU ok state=running dev=/dev/fastrpc-cdsp cdsprpcd=running
#   NPU skip reason=<why nothing was loaded>
#   NPU fail state=<state> insmod=<rc>
#
# The handhelds ship the 32300000.remoteproc-cdsp platform device disabled; the module
# registers it, the remoteproc driver then brings the DSP up. Two properties of that
# module shape everything here:
#
#   * It can be loaded once per boot. A second insmod fails with EIO while the device is
#     registered (verified on both devices), and rmmod leaves the registered device
#     behind, so the module is never unloaded and never probed twice.
#   * Because the device stays registered, switching the DSP afterwards is just the
#     standard remoteproc state file: `stop` releases the DSP and its /dev node, `start`
#     brings it back. That is the enable/disable pair; insmod is a one-time precondition.
#
# The payload carries one directory per kernel (npu/6.6.87/, npu/5.15.123/), because the
# device is the same node on both but the loader is not: the Odin 3's 6.6 GKI takes the
# hand-assembled image, the Nova's 5.15 takes the one Kbuild built against a matching
# tree. This picks by kernel version and loads nothing on anything else — a mismatched
# module is the most likely way to get the stock driver to restart the device. For the
# same reason panic_on_oops goes to 0 before the load and stays there: the panel is worth
# more than a reboot on a fault that this module's own load would provoke.
set -u

TMP=/data/local/tmp/neuralscale-npu
RPROC_NAME=32300000.remoteproc-cdsp
HERE=$(dirname "$0")

# The kernel an image was built for, e.g. 6.6.87 out of 6.6.87-android15-8-maybe-dirty-4k.
# Both halves are pinned: the directory the module lives in, and the checksum it must have.
pick_module() {
    case "$(uname -r)" in
        6.6.87-*)
            [ "$(getprop ro.soc.model)" = CQ8725S ] || return 1
            KVER=6.6.87
            KO_SHA=a06279d165713227cb8ee0e36967ccb83309278d814de34979953e5253815c1c
            ;;
        5.15.123-*)
            KVER=5.15.123
            KO_SHA=8c436da287a5d95c079af83afb1fdf08dbb95a17561c17ac013ee3e9462050cc
            ;;
        *) return 1 ;;
    esac
    KO="$HERE/$KVER/enable_cdsp_$KVER.ko"
    return 0
}

say() { code=$1; shift; echo "NPU $*"; exit "$code"; }

# rpdir: the sysfs directory of the CDSP remoteproc, empty while the device is absent.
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
wait_state() { # <expected> <tenths>
    i=0
    while [ "$i" -lt "$2" ]; do
        [ "$(state)" = "$1" ] && return 0
        sleep 0.1
        i=$((i + 1))
    done
    return 1
}

st=$(state)
pick_module || say 0 "skip reason=kernel-$(uname -r)"

if [ "$st" != running ]; then
    # The module is the one-time precondition: with the device registered below, every
    # later enable of this boot is the state file alone.
    if [ -z "$(rpdir)" ] && ! grep -q '^enable_cdsp_kcfi ' /proc/modules; then
        [ -f "$KO" ] || say 1 "fail reason=module-missing"
        sum=$(sha256sum "$KO" 2>/dev/null | cut -d' ' -f1)
        [ "$sum" = "$KO_SHA" ] || say 1 "fail reason=module-changed"
        mkdir -p "$TMP"
        # The loader wants a root-owned copy; the payload directory is the app's.
        cp "$KO" "$TMP/module.ko" && chmod 644 "$TMP/module.ko" ||
            say 1 "fail reason=copy"
        echo 0 > /proc/sys/kernel/panic_on_oops
        insmod "$TMP/module.ko" 2>/dev/null
        rc=$?
        [ "$rc" -eq 0 ] || say 1 "fail state=$(state) insmod=$rc"
        wait_state running 40
    fi
    st=$(state)
    if [ "$st" = offline ] || [ "$st" = stopped ]; then
        d=$(rpdir)
        [ -n "$d" ] || say 1 "fail reason=no-remoteproc"
        echo start > "$d/state" 2>/dev/null
        wait_state running 40
    fi
    st=$(state)
    [ "$st" = running ] || say 1 "fail state=$st"
fi

# The system heap DMA-BUF heap ships read-only. The fastrpc node differs by kernel: 6.6
# creates /dev/fastrpc-cdsp, 5.15 only the shared qcom,system heap.
chmod 0666 /dev/dma_heap/system 2>/dev/null
chmod 0666 /dev/fastrpc-cdsp 2>/dev/null
chmod 0666 /dev/adsprpc-smd 2>/dev/null
# Qualcomm's userspace DSP helper: dspqueue/RPC services the QNN runtime may ask for.
start vendor.cdsprpcd 2>/dev/null
i=0
while [ "$i" -lt 20 ]; do
    [ "$(getprop init.svc.vendor.cdsprpcd)" = running ] && break
    sleep 0.1
    i=$((i + 1))
done

# The device node is the kernel's signature: 6.6 exposes fastrpc-cdsp, 5.15 keeps one
# fastrpc node for every domain and selects the DSP by domain id (3 is the CDSP).
dev=-
for n in /dev/fastrpc-cdsp /dev/adsprpc-smd; do
    [ -e "$n" ] && dev=$n && break
done
say 0 "ok state=$(state) dev=$dev cdsprpcd=$(getprop init.svc.vendor.cdsprpcd)"

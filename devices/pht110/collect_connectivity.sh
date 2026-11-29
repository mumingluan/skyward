#!/system/bin/sh
# Start before the first Wi-Fi or screen power cycle. The terminal can then close.
if [ "${1:-}" = watch ]; then
    folder=/sdcard/Skyward
    mkdir -p "$folder" || exit 1
    run=$(mktemp -d "$folder/uart-emi-XXXXXX") || exit 1
    nohup sh "$0" record "$run" </dev/null >"$run/collector.log" 2>&1 &
    recorder=$!
    sleep 1
    if ! kill -0 "$recorder" 2>/dev/null || [ ! -s "$run/kernel.log" ]; then
        echo "Capture did not start. See $run/collector.log" >&2
        exit 1
    fi
    echo "Recording for 120 seconds in $run"
    exit 0
fi
if [ "${1:-}" = record ]; then
    run=${2:?missing recording directory}
    timeout 120 dmesg -w >"$run/kernel.log" &
    logger=$!
    sh "$0" >"$run/before.txt" 2>&1
    while kill -0 "$logger" 2>/dev/null; do
        sync -d "$run/kernel.log" || break
        sleep 2
    done
    wait "$logger"
    result=$?
    case "$result" in 0|124|143) ;; *) echo "dmesg exited: $result" >&2; exit "$result";; esac
    sh "$0" >"$run/after.txt" 2>&1
    sync -f "$run"
    exit $?
fi
# With 'save', keep the snapshot in shared storage across a reboot.
if [ "${1:-}" = save ]; then
    folder=/sdcard/Skyward
    mkdir -p "$folder" || exit 1
    report=$(mktemp "$folder/uart-emi-XXXXXX") || exit 1
    echo "Saving $report"
    sh "$0" >"$report" 2>&1 || exit 1
    echo "Saved $report"
    exit 0
fi
printf 'model=%s mode=%s slot=%s\n' "$(getprop ro.product.model)" "$(getprop ro.bootmode)" "$(getprop ro.boot.slot_suffix)"
printf 'uptime '; cat /proc/uptime
printf 'boot id '; cat /proc/sys/kernel/random/boot_id
dt=/sys/firmware/devicetree/base
for node in "$dt"/reserved-memory/*consys* "$dt"/reserved-memory/*wifi* "$dt"/soc/wifi@* "$dt"/soc/consys@* "$dt"/soc/connv3@*; do
    [ -d "$node" ] || continue
    echo "$node"
    for key in reg emi-addr emi-size conninfra-emi-addr conninfra-emi-size memory-region phandle; do
        [ -r "$node/$key" ] || continue
        printf '  %s ' "$key"; od -An -tx1 "$node/$key"
    done
done
echo '--- LK connectivity and coprocessor setup ---'
if [ -r /proc/pl_lk ]; then
    tr '\000' '\n' </proc/pl_lk | grep -Ei 'lk boot mode|platform_load_connsys|conninfra_smc_set_emi_addr|consys_wifi_emi|name:consys_emi|load (sspm|spm|mcupm|scp|connsys) takes|spmfw_.*partition' || :
fi
echo '--- kernel drivers ---'
cut -d' ' -f1 /proc/modules | grep -E '^(sspm_v3|scp|vcp|mcupm|mtk_lpm.*|connscp|conninfra|connfem|uarthub_drv|8250_mtk|mtk_uart_apdma|btmtk_uart_unify|wlan_drv_gen4m.*)$'
for device in /sys/class/tty/ttyS3/device /sys/bus/platform/devices/*sspm /sys/bus/platform/devices/*mcupm /sys/bus/platform/devices/*uarthub*; do
    [ -d "$device" ] || continue
    echo "$device"
    for link in driver dma:rx dma:tx; do
        [ -L "$device/$link" ] && readlink "$device/$link"
    done
done
echo '--- serial and SPM state ---'
grep '^3:' /proc/tty/driver/serial
for name in spmfw_version spm_resource_req; do
    file=/proc/mtk_lpm/spm/$name
    [ -r "$file" ] && cat "$file"
done
echo '--- driver events retained in this boot ---'
dmesg | awk '
    /emimpu_violation_irq:/ {handlers++}
    /\[MIUKP\]emiid/ {if (!kp++) first=$0; last=$0}
    /\[MIUMPU\]emiid/ {mpu++}
    /UARTHUB SPM RES|intfhub_dev0_tx_err|uarthub_err_cb|wakeup_uarthub.*(retry\[0\]|fail)|uart_send_(query_uart_cmd|and_recv wait event timeout)|load_rom_patch|emi_mng_init|unable to get emi_addr|sw emi ring init fail|connv3_core_pre_cal_work_handler|probe success|WMT turn on WIFI|mtk_wcn_wlan_func_ctrl/ {print}
    END {
        printf "Retained log lines: EMI IRQ handler=%d, MIUKP channel reports=%d, MIUMPU channel reports=%d\n", handlers, kp, mpu
        if (kp) print "First MIUKP:", first, "\nLast MIUKP:", last
    }'
printf 'network interfaces: '; ls /sys/class/net

#!/bin/sh
# Build against the prepared PHT110 SDK, vendor headers and patched OPPO tree.
# In the build container: sh build-recovery-wlan.sh /task -j8
set -eu
build=$(cd "${1:?supply the PHT110 build materials directory}" && pwd -P)
shift
driver="$build/driver"
src="$driver/clean-tree/vendor/mediatek/kernel_modules/connectivity/wlan/core/gen4m"
platform="$driver/platform-headers"
export PATH="$build/sdk/toolchain/bin:$PATH"

includes="-I$driver/vendor-include -idirafter $platform/include"
for subdir in \
    drivers/misc/mediatek/include drivers/misc/mediatek/include/mt-plat \
    drivers/misc/mediatek/eccci/inc drivers/misc/mediatek/mddp/include \
    drivers/misc/mediatek/connectivity/power_throttling drivers/misc/mediatek/connectivity/common \
    drivers/misc/mediatek/emi/mt6985 drivers/misc/mediatek/emi/submodule \
    drivers/misc/mediatek/pmic/include drivers/misc/mediatek/power_throttling \
    drivers/gpu/drm/mediatek/mediatek_v2 drivers/devfreq net net/wireless
do
    includes="$includes -I$platform/$subdir"
done

exec make -C "$build/sdk/src-pht110" O="$build/sdk/out-pht110" M="$src" TOP="$driver" \
    ARCH=arm64 LLVM=1 LLVM_IAS=1 CROSS_COMPILE=aarch64-linux-gnu- \
    MODULE_NAME=wlan_drv_gen4m_6985_6639 CONFIG_MTK_COMBO_WIFI_HIF=pcie \
    MTK_COMBO_CHIP=MT6639 WLAN_CHIP_ID=6639 MTK_ANDROID_WMT=y MTK_ANDROID_EMI=y CONNAC_VER=3_0 \
    WM_RAM=mobile CONFIG_WLAN_PLATFORM=mt6985 CONFIG_MTK_PLATFORM=mt6985 \
    CONFIG_MTK_WIFI_MDDP_SUPPORT=y CONFIG_MTK_WIFI_CCCI_SUPPORT=y MTK_WLAN_SERVICE=yes \
    TARGET_BUILD_VARIANT=user CONFIG_MTK_EMI=m CONFIG_MTK_AEE_FEATURE=y CONFIG_MTK_AEE_AED=m \
    CONFIG_MTK_DVFSRC=m CONFIG_MTK_DEVAPC=m CONFIG_MTK_ADVANCED_80211_MLO=y CFG_NL80211_TESTMODE=y \
    CONFIG_PHT110_RECOVERY_PCI_DMA=y CONFIG_RX_PAGE_POOL=n CONFIG_RX_ZERO_COPY=y \
    CONFIG_MTK_HOST_OFFLOAD_SUPPORT=n KBUILD_EXTRA_SYMBOLS="$build/abi/vendor.symvers" \
    KCFLAGS="$includes" "$@" modules

# EinsOS für Cuttlefish, das virtuelle Referenzgerät von AOSP.

$(call inherit-product, device/google/cuttlefish/vsoc_x86_64_only/phone/aosp_cf.mk)
$(call inherit-product, vendor/einsos/common.mk)

# PRODUCT_DEVICE bleibt vsoc_x86_64_only: darüber findet das Build-System die BoardConfig.mk.
PRODUCT_NAME := einsos_cf_x86_64
PRODUCT_DEVICE := vsoc_x86_64_only
PRODUCT_BRAND := EinsOS
PRODUCT_MANUFACTURER := EinsOS
PRODUCT_MODEL := EinsOS Cuttlefish

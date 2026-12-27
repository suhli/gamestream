# SPDX-License-Identifier: MIT OR Apache-2.0
# Makefile for stream-capture (Rockchip RV1106 native HDMI + RKMPI hardware encoder)
#
# Targets:
#   make              - Cross-compile `build/stream-capture` using LUCKFOX_SDK_PATH (uClibc + RKMPI)
#   make host-test    - Compile and run host C unit tests (IPC framing, bounds, metrics)
#   make clean        - Remove build artifacts

LUCKFOX_SDK_PATH ?=
TOOLCHAIN_PREFIX ?= $(LUCKFOX_SDK_PATH)/tools/linux/toolchain/arm-rockchip830-linux-uclibcgnueabihf/bin/arm-rockchip830-linux-uclibcgnueabihf-
TARGET_CC        ?= $(TOOLCHAIN_PREFIX)gcc
TARGET_STRIP     ?= $(TOOLCHAIN_PREFIX)strip
HOST_CC          ?= gcc

SDK_INC          := $(LUCKFOX_SDK_PATH)/media/out/include
SDK_LIB          := $(LUCKFOX_SDK_PATH)/media/out/lib

BUILD_DIR        := build
TARGET           := $(BUILD_DIR)/stream-capture

SRCS := \
	src/ipc_proto.c \
	src/ipc_client.c \
	src/metrics.c \
	src/v4l2_hdmi.c \
	src/rkmpi_venc.c \
	src/alsa_opus.c \
	src/main.c

CFLAGS_COMMON := -std=c11 -O2 -Wall -Wextra -Werror=implicit-function-declaration -fno-strict-aliasing
CFLAGS_RV1106 := $(CFLAGS_COMMON) -DRV1106_1103 -Iinclude -I$(SDK_INC) -I$(SDK_INC)/libdrm -I$(SDK_INC)/rga -I$(SDK_INC)/rockchip
LDFLAGS_RV1106 := -L$(SDK_LIB) -Wl,-rpath-link,$(SDK_LIB) -Wl,-rpath,/oem/usr/lib:/oem/lib
LDLIBS_RV1106  := -lrockit -lrockchip_mpp -lrga -lpthread -ldl -lm

.PHONY: all check-sdk host-test clean

all: check-sdk $(TARGET)

check-sdk:
	@if [ -z "$(LUCKFOX_SDK_PATH)" ]; then \
		echo "ERROR: LUCKFOX_SDK_PATH is not set. Point it to the external luckfox-pico SDK directory." >&2; \
		exit 1; \
	fi
	@if [ ! -x "$(TARGET_CC)" ]; then \
		echo "ERROR: Luckfox uClibc compiler not found at $(TARGET_CC)" >&2; \
		exit 1; \
	fi
	@if [ ! -f "$(SDK_INC)/rk_mpi_venc.h" ] || [ ! -f "$(SDK_LIB)/librockit.so" ]; then \
		echo "ERROR: RKMPI headers or librockit.so missing under $(LUCKFOX_SDK_PATH)/media/out/" >&2; \
		exit 1; \
	fi

$(TARGET): $(SRCS) include/*.h
	@mkdir -p $(BUILD_DIR)
	$(TARGET_CC) $(CFLAGS_RV1106) $(SRCS) -o $@ $(LDFLAGS_RV1106) $(LDLIBS_RV1106)
	$(TARGET_STRIP) --strip-unneeded $@
	@ls -lh $@

host-test:
	@mkdir -p $(BUILD_DIR)
	$(HOST_CC) $(CFLAGS_COMMON) -Iinclude src/ipc_proto.c src/ipc_client.c src/metrics.c tests/test_ipc_proto.c -lpthread -o $(BUILD_DIR)/test_ipc_proto
	./$(BUILD_DIR)/test_ipc_proto

clean:
	rm -rf $(BUILD_DIR)

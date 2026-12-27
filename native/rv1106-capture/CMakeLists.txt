# SPDX-License-Identifier: MIT OR Apache-2.0
cmake_minimum_required(VERSION 3.15)

set(SDK_PATH "$ENV{LUCKFOX_SDK_PATH}")
if(NOT SDK_PATH)
  message(FATAL_ERROR "Please set LUCKFOX_SDK_PATH to the external luckfox-pico SDK directory")
endif()

set(CMAKE_SYSTEM_NAME Linux)
set(CMAKE_SYSTEM_PROCESSOR arm)
set(CMAKE_C_COMPILER "${SDK_PATH}/tools/linux/toolchain/arm-rockchip830-linux-uclibcgnueabihf/bin/arm-rockchip830-linux-uclibcgnueabihf-gcc")

project(stream_capture LANGUAGES C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)

set(THREADS_PREFER_PTHREAD_FLAG ON)
find_package(Threads REQUIRED)

add_executable(stream-capture
  src/ipc_proto.c
  src/ipc_client.c
  src/metrics.c
  src/v4l2_hdmi.c
  src/rkmpi_venc.c
  src/alsa_opus.c
  src/main.c
)

target_compile_definitions(stream-capture PRIVATE RV1106_1103)

target_include_directories(stream-capture PRIVATE
  "${CMAKE_CURRENT_SOURCE_DIR}/include"
  "${SDK_PATH}/media/out/include"
  "${SDK_PATH}/media/out/include/libdrm"
  "${SDK_PATH}/media/out/include/rga"
  "${SDK_PATH}/media/out/include/rockchip"
)

target_compile_options(stream-capture PRIVATE
  -O2
  -Wall
  -Wextra
  -Werror=implicit-function-declaration
  -fno-strict-aliasing
)

target_link_directories(stream-capture PRIVATE
  "${SDK_PATH}/media/out/lib"
)

target_link_options(stream-capture PRIVATE
  "-Wl,-rpath-link,${SDK_PATH}/media/out/lib"
  "-Wl,-rpath,/oem/usr/lib:/oem/lib"
)

target_link_libraries(stream-capture PRIVATE
  rockit
  rockchip_mpp
  rga
  Threads::Threads
  dl
  m
)

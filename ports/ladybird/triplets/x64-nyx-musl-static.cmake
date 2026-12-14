# vcpkg triplet for Nyx: static x86_64 Linux/musl, release only, built by the Nyx cross
# toolchain (ports/ladybird/toolchain/setup-sysroot.sh -> ~/nyx-toolchain).
#
# To vcpkg's platform expressions this is "linux" (VCPKG_CMAKE_SYSTEM_NAME Linux): Nyx speaks
# Linux syscall numbers and the binaries are ordinary static musl executables. Ports that need
# something Nyx lacks are dropped from the manifest instead (ports/ladybird/vcpkg.json).
set(VCPKG_TARGET_ARCHITECTURE x64)
set(VCPKG_CRT_LINKAGE static)
set(VCPKG_LIBRARY_LINKAGE static)
set(VCPKG_CMAKE_SYSTEM_NAME Linux)
set(VCPKG_BUILD_TYPE release)

if(DEFINED ENV{NYX_TOOLCHAIN})
    set(_nyx_tc "$ENV{NYX_TOOLCHAIN}")
else()
    set(_nyx_tc "$ENV{HOME}/nyx-toolchain")
endif()
set(VCPKG_CHAINLOAD_TOOLCHAIN_FILE "${_nyx_tc}/nyx-toolchain.cmake")
# Autotools ports: vcpkg otherwise derives --host from the compiler's name ("nyx-clang" -> "nyx"),
# which config.sub rejects ("machine 'nyx-unknown' not recognized"). What the binaries actually
# are is x86_64 Linux/musl.
set(VCPKG_MAKE_BUILD_TRIPLET "--host=x86_64-linux-musl")
# HOME must reach the port builds so the line above resolves inside them too.
set(VCPKG_ENV_PASSTHROUGH HOME NYX_TOOLCHAIN)

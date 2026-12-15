# Nyx stand-in for ANGLE. See vcpkg.json and gen_stubs.py.
#
# Same source as Ladybird's own overlay port (chromium/7258), but only its include/ is used:
# Ladybird compiles against ANGLE's EGL/GLES headers (incl. eglext_angle.h, gl2ext_angle.h) and links
# unofficial::angle::libEGL / libGLESv2. Those two targets are provided here as static libraries of
# generated no-op functions.
vcpkg_from_github(
    OUT_SOURCE_PATH SOURCE_PATH
    REPO google/angle
    REF 79ac1a8cd767a32cce6401203e20c4bd4ca4d539
    SHA512 a3d5d09460f05f1f1c081411bf15f585bb8add5f3db7c4854dc2cf2ef1fd22dd5b2dd5d3de78bfb8bcdae8459dd9581f7dce331acd34053c87c84cfe6c3d134c
    HEAD_REF main
)

file(COPY "${CMAKE_CURRENT_LIST_DIR}/stub/" DESTINATION "${SOURCE_PATH}/nyx-stub")
file(COPY "${CMAKE_CURRENT_LIST_DIR}/gen_stubs.py" DESTINATION "${SOURCE_PATH}/nyx-stub")

vcpkg_cmake_configure(
    SOURCE_PATH "${SOURCE_PATH}/nyx-stub"
    OPTIONS -DANGLE_INCLUDE=${SOURCE_PATH}/include
)
vcpkg_cmake_install()

file(INSTALL "${CMAKE_CURRENT_LIST_DIR}/unofficial-angle-config.cmake" DESTINATION "${CURRENT_PACKAGES_DIR}/share/unofficial-angle")
vcpkg_install_copyright(FILE_LIST "${SOURCE_PATH}/LICENSE")
set(VCPKG_POLICY_EMPTY_INCLUDE_FOLDER disabled)

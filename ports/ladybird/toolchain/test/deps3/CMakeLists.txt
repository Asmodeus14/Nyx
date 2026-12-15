# L9–L10 gate, consumed the way Ladybird consumes these packages (find_package / pkg-config).
cmake_minimum_required(VERSION 3.25)
project(deps3 CXX C)
set(CMAKE_CXX_STANDARD 23)

find_package(PkgConfig REQUIRED)
find_package(unofficial-skia CONFIG REQUIRED)
find_package(SDL3 CONFIG REQUIRED)
find_package(libavif CONFIG REQUIRED)
pkg_check_modules(Jxl REQUIRED IMPORTED_TARGET libjxl)
pkg_check_modules(DAV1D REQUIRED IMPORTED_TARGET dav1d)

# ICU's data comes from the shared file via the stub (which calls u_setDataDirectory, in icuuc) —
# so ICU::uc is linked explicitly, and the 33 MB `data` component deliberately is not.
find_package(ICU REQUIRED COMPONENTS uc)

add_executable(deps3 deps3.cpp ${NYX_ICU_STUB})
target_link_libraries(deps3 PRIVATE unofficial::skia::skia SDL3::SDL3 avif PkgConfig::Jxl PkgConfig::DAV1D ICU::uc)

cmake_minimum_required(VERSION 3.25)
project(angle_nyx_stub C)
set(CMAKE_C_STANDARD 23) # unnamed parameters in the generated definitions

find_package(Python3 REQUIRED COMPONENTS Interpreter)
add_custom_command(
    OUTPUT egl_stub.c gles_stub.c
    COMMAND Python3::Interpreter ${CMAKE_CURRENT_SOURCE_DIR}/gen_stubs.py ${ANGLE_INCLUDE}
            ${CMAKE_CURRENT_BINARY_DIR}/egl_stub.c ${CMAKE_CURRENT_BINARY_DIR}/gles_stub.c
    DEPENDS ${CMAKE_CURRENT_SOURCE_DIR}/gen_stubs.py
)

add_library(libEGL STATIC ${CMAKE_CURRENT_BINARY_DIR}/egl_stub.c)
add_library(libGLESv2 STATIC ${CMAKE_CURRENT_BINARY_DIR}/gles_stub.c)
set_target_properties(libEGL PROPERTIES OUTPUT_NAME EGL)
set_target_properties(libGLESv2 PROPERTIES OUTPUT_NAME GLESv2)
foreach(t libEGL libGLESv2)
    target_include_directories(${t} PRIVATE ${ANGLE_INCLUDE} INTERFACE $<INSTALL_INTERFACE:include>)
endforeach()

install(TARGETS libEGL libGLESv2 EXPORT unofficial-angle-targets ARCHIVE DESTINATION lib)
install(EXPORT unofficial-angle-targets NAMESPACE unofficial::angle:: DESTINATION share/unofficial-angle)
install(DIRECTORY ${ANGLE_INCLUDE}/EGL ${ANGLE_INCLUDE}/GLES ${ANGLE_INCLUDE}/GLES2 ${ANGLE_INCLUDE}/GLES3 ${ANGLE_INCLUDE}/KHR
        DESTINATION include)

# The Nyx front-end: Ladybird pages shown in a Meridian window (source of truth: the Nyx repo,
# ports/ladybird/ui-nyx/, copied here by ports/ladybird/configure.sh).
#
# ★ ONE binary for every Ladybird process (busybox-style). Each helper links nearly the same
# libraries (LibWeb, LibJS, skia, ...), so five separate static executables were ~500 MB of mostly
# the same code. Here each service's own main.cpp is compiled with its `ladybird_main` renamed, all
# service libraries are linked once, and main.cpp dispatches on basename(argv[0]). The bundle ships
# libexec/<Service> as HARD LINKS to bin/Ladybird, so Ladybird's unchanged helper lookup
# (LibWebView get_paths_for_helper_process) execs the same file under the helper's name.

add_executable(ladybird main.cpp NyxWindow.cpp Toolbar.cpp)
target_link_libraries(ladybird PRIVATE LibCore LibGfx LibMain LibURL LibWeb LibWebView skia)

# Service -> its static library plus the extra libraries its own executable linked.
set(NYX_MULTICALL_SERVICES WebContent RequestServer ImageDecoder WebWorker Compositor)
set(NYX_LIBS_WebContent     webcontentservice LibSandbox LibURL)
set(NYX_LIBS_RequestServer  requestserverservice)
set(NYX_LIBS_ImageDecoder   imagedecoderservice LibCore LibMain LibSandbox LibThreading)
set(NYX_LIBS_WebWorker      webworkerservice LibSandbox OpenSSL::Crypto OpenSSL::SSL)
set(NYX_LIBS_Compositor     compositorservice LibCore LibMain LibSandbox LibWebView)

foreach(svc IN LISTS NYX_MULTICALL_SERVICES)
    add_library(nyx_main_${svc} OBJECT ${LADYBIRD_SOURCE_DIR}/Services/${svc}/main.cpp)
    target_compile_definitions(nyx_main_${svc} PRIVATE ladybird_main=nyx_${svc}_main)
    target_include_directories(nyx_main_${svc} PRIVATE
        ${LADYBIRD_SOURCE_DIR} ${LADYBIRD_SOURCE_DIR}/Services ${CMAKE_BINARY_DIR} ${CMAKE_BINARY_DIR}/Services)
    target_link_libraries(nyx_main_${svc} PRIVATE ${NYX_LIBS_${svc}})
    target_link_libraries(ladybird PRIVATE nyx_main_${svc} ${NYX_LIBS_${svc}})
endforeach()

# The per-service sandbox entry points each executable compiled in (namespaced, no clashes). On Nyx
# every helper runs with --disable-sandbox, but the symbols must link.
target_sources(ladybird PRIVATE
    ${LADYBIRD_SOURCE_DIR}/Services/RendererSandboxLinux.cpp
    ${LADYBIRD_SOURCE_DIR}/Services/ImageDecoder/SandboxLinux.cpp
    ${LADYBIRD_SOURCE_DIR}/Services/Compositor/SandboxLinux.cpp)
target_include_directories(ladybird PRIVATE
    ${LADYBIRD_SOURCE_DIR} ${LADYBIRD_SOURCE_DIR}/Services ${CMAKE_BINARY_DIR} ${CMAKE_BINARY_DIR}/Services)

create_ladybird_bundle(ladybird)

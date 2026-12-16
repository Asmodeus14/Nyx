# The Nyx front-end: Ladybird pages shown in a Meridian window (source of truth: the Nyx repo,
# ports/ladybird/ui-nyx/, copied here by ports/ladybird/configure.sh).
add_executable(ladybird main.cpp NyxWindow.cpp)
target_link_libraries(ladybird PRIVATE LibCore LibGfx LibMain LibURL LibWeb LibWebView)
create_ladybird_bundle(ladybird)

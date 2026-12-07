cmake_minimum_required(VERSION 3.20)
project(zime_tsf LANGUAGES CXX RC)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

add_library(zime-tsf SHARED
    globals.cpp
    pipe_client.cpp
    display_attr.cpp
    langbar.cpp
    text_service.cpp
    register.cpp
    class_factory.cpp
    zime_tsf.rc
    zime_tsf.def
)

target_compile_definitions(zime-tsf PRIVATE
    UNICODE
    _UNICODE
    WIN32_LEAN_AND_MEAN
    NOMINMAX
)

target_compile_options(zime-tsf PRIVATE /utf-8)

# Static CRT (/MT) so AppContainer / UWP processes (Win11 Notepad, Edge) load cleanly with zero VC runtime DLL dependency
set_property(TARGET zime-tsf PROPERTY MSVC_RUNTIME_LIBRARY "MultiThreaded")

target_link_libraries(zime-tsf PRIVATE
    ole32
    oleaut32
    uuid
    advapi32
    user32
    gdi32
    shell32
    shlwapi
)

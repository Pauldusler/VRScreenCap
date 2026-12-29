# Build (Visual Studio 2022 Build Tools are enough):
#   cmake -S . -B ../target/uu3d-plugin -G "Visual Studio 17 2022" -A x64
#   cmake --build ../target/uu3d-plugin --config Release
#   ctest --test-dir ../target/uu3d-plugin -C Release --output-on-failure
cmake_minimum_required(VERSION 3.20)
project(katanga-frame-drawn CXX)

set(UU3D_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../../UU3D" CACHE PATH
    "Checkout of https://github.com/oneup03/UU3D, only its plugin header is used")
if(NOT EXISTS "${UU3D_DIR}/include/uevr/API.h")
    message(FATAL_ERROR "No plugin header in ${UU3D_DIR}, set UU3D_DIR")
endif()

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
# The DLL ends up in a game, it must not need a runtime to be installed.
set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
add_compile_options(/W4 /utf-8 /DUNICODE /D_UNICODE /DWIN32_LEAN_AND_MEAN /DNOMINMAX)
include_directories("${UU3D_DIR}/include")

add_library(KatangaFrameDrawn SHARED plugin.cpp)

enable_testing()
add_executable(plugin-test test.cpp)
target_link_libraries(plugin-test d3d11 d3d12 dxgi d3dcompiler)
add_dependencies(plugin-test KatangaFrameDrawn)
foreach(api d3d11 d3d12)
    add_test(NAME ${api} COMMAND plugin-test ${api} $<TARGET_FILE:KatangaFrameDrawn>)
endforeach()

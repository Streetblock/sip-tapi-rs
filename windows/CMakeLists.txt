cmake_minimum_required(VERSION 3.20)
project(StreetblockSipTapi LANGUAGES C)

if(NOT WIN32 OR NOT CMAKE_SIZEOF_VOID_P EQUAL 8 OR
   CMAKE_SYSTEM_PROCESSOR MATCHES "^(ARM|arm|aarch)")
    message(FATAL_ERROR "Build with an x64 Windows toolchain")
endif()

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_library(StreetblockSipTapi SHARED provider.c)
set_target_properties(StreetblockSipTapi PROPERTIES PREFIX "" SUFFIX ".tsp")
target_link_libraries(StreetblockSipTapi PRIVATE user32)

add_executable(tapi-probe tapi_probe.c)
target_link_libraries(tapi-probe PRIVATE tapi32)
add_executable(StreetblockSip WIN32 background.c)
target_link_libraries(StreetblockSip PRIVATE advapi32 shell32 user32)
if(MINGW)
    target_link_options(tapi-probe PRIVATE -municode)
    target_link_options(StreetblockSip PRIVATE -municode)
endif()

if(MSVC)
    set_property(TARGET StreetblockSipTapi tapi-probe StreetblockSip PROPERTY
                 MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
    target_compile_options(StreetblockSipTapi PRIVATE /W4)
    target_compile_options(tapi-probe PRIVATE /W4)
    target_compile_options(StreetblockSip PRIVATE /W4)
else()
    target_compile_options(StreetblockSipTapi PRIVATE -Wall -Wextra -Werror)
    target_compile_options(tapi-probe PRIVATE -Wall -Wextra -Werror)
    target_compile_options(StreetblockSip PRIVATE -Wall -Wextra -Werror)
endif()

# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 IT Beratung Hermann GmbH and contributors

add_library(fakedaemon STATIC fakedaemon.cpp)
target_link_libraries(fakedaemon PUBLIC wuselclient Qt6::Test)

find_program(DBUS_RUN_SESSION dbus-run-session REQUIRED)

# Every test gets a home and a private bus without activatable services, and refuses to run without that:
# neither the user's session nor a real daemon must ever be involved.
foreach(name statusclienttest overlayplugintest fileitemactiontest)
    add_executable(${name} ${name}.cpp)
    target_link_libraries(${name} fakedaemon Qt6::Widgets KF6::CoreAddons KF6::KIOCore KF6::KIOWidgets)
    add_test(NAME ${name} COMMAND sh ${CMAKE_CURRENT_SOURCE_DIR}/isolated.sh ${CMAKE_CURRENT_SOURCE_DIR}/session.conf $<TARGET_FILE:${name}>)
    set_tests_properties(${name} PROPERTIES
        TIMEOUT 300
        ENVIRONMENT "WUSEL_PRIVATE_BUS=1;QT_QPA_PLATFORM=offscreen;LANGUAGE=en;WUSEL_PLUGIN_ROOT=${CMAKE_RUNTIME_OUTPUT_DIRECTORY}"
    )
endforeach()
target_compile_definitions(overlayplugintest PRIVATE EMBLEMS="${EMBLEMS}")

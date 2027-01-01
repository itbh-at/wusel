# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 IT Beratung Hermann GmbH and contributors

cmake_minimum_required(VERSION 3.22)
project(wusel-dolphin LANGUAGES CXX)

# Dolphin only looks for plugins next to Qt's own, hence /usr and not /usr/local.
if(CMAKE_INSTALL_PREFIX_INITIALIZED_TO_DEFAULT)
    set(CMAKE_INSTALL_PREFIX /usr CACHE PATH "Install prefix" FORCE)
endif()
if(NOT CMAKE_BUILD_TYPE)
    set(CMAKE_BUILD_TYPE RelWithDebInfo CACHE STRING "Build type" FORCE)
endif()

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(KDE_INSTALL_USE_QT_SYS_PATHS ON)

find_package(ECM 6.0 REQUIRED NO_MODULE)
list(APPEND CMAKE_MODULE_PATH ${ECM_MODULE_PATH})
include(KDEInstallDirs)
include(KDECMakeSettings)
include(KDECompilerSettings NO_POLICY_SCOPE)

find_package(Qt6 6.4 REQUIRED COMPONENTS Core DBus Network Widgets)
find_package(KF6 6.0 REQUIRED COMPONENTS CoreAddons I18n KIO)

add_definitions(-DTRANSLATION_DOMAIN="wusel-dolphin")

add_library(wuselclient STATIC mounts.cpp connection.cpp statusclient.cpp)
set_target_properties(wuselclient PROPERTIES POSITION_INDEPENDENT_CODE ON)
target_include_directories(wuselclient PUBLIC ${CMAKE_CURRENT_SOURCE_DIR})
target_link_libraries(wuselclient PUBLIC Qt6::Core Qt6::DBus Qt6::Network)

kcoreaddons_add_plugin(wuseloverlay SOURCES overlayplugin.cpp INSTALL_NAMESPACE "kf6/overlayicon")
target_link_libraries(wuseloverlay PRIVATE wuselclient KF6::KIOCore)

kcoreaddons_add_plugin(wuselfileitemaction SOURCES fileitemaction.cpp INSTALL_NAMESPACE "kf6/kfileitemaction")
target_link_libraries(wuselfileitemaction PRIVATE wuselclient KF6::CoreAddons KF6::I18n KF6::KIOCore KF6::KIOWidgets Qt6::Widgets)

# The emblems of the Nautilus extension, under names of our own: both packages
# can be installed side by side, and then must not own the same files.
set(EMBLEMS ${CMAKE_CURRENT_SOURCE_DIR}/../nautilus/emblems)
foreach(state online-only cached partial pinned pinned-pending pinned-stale modified uploading sync-error locked group-folder)
    string(REPLACE "online-only" "cloud" emblem ${state})
    install(FILES ${EMBLEMS}/wusel-emblem-${emblem}.svg
        DESTINATION ${KDE_INSTALL_ICONDIR}/hicolor/scalable/emblems RENAME wusel-dolphin-${state}.svg)
endforeach()

ki18n_install(po)

if(BUILD_TESTING)
    find_package(Qt6 REQUIRED COMPONENTS Test)
    add_subdirectory(tests)
endif()

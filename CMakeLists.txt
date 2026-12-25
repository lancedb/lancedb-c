# SPDX-License-Identifier: Apache-2.0

cmake_minimum_required(VERSION 3.22)

include(cmake/LanceDBVersion.cmake)
project(lancedb-c VERSION ${LANCEDB_PROJECT_VERSION})

include(GNUInstallDirs)
include(CMakePackageConfigHelpers)

# The binding follows its own tag-derived SemVer line. Before 1.0 a minor
# release may change the C ABI, so the Linux SONAME tracks major.minor. From
# 1.0 onward the major version is the compatibility boundary.
if(PROJECT_VERSION_MAJOR EQUAL 0)
  set(LANCEDB_SOVERSION "${PROJECT_VERSION_MAJOR}.${PROJECT_VERSION_MINOR}")
else()
  set(LANCEDB_SOVERSION "${PROJECT_VERSION_MAJOR}")
endif()

set(LANCEDB_GENERATED_INCLUDE_DIR "${CMAKE_BINARY_DIR}/generated/include")
set(LANCEDB_GENERATED_HEADER "${LANCEDB_GENERATED_INCLUDE_DIR}/lancedb.h")
lancedb_render_header(
  "${CMAKE_CURRENT_SOURCE_DIR}/include/lancedb.h"
  "${LANCEDB_GENERATED_HEADER}"
  "${LANCEDB_VERSION}"
)
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS
  "${CMAKE_CURRENT_SOURCE_DIR}/include/lancedb.h")

# macOS support is Apple Silicon only. Require exactly one arm64 architecture
# when CMAKE_OSX_ARCHITECTURES is explicit so a universal build cannot produce
# two Cargo artifacts.
if(APPLE AND CMAKE_OSX_ARCHITECTURES)
  list(LENGTH CMAKE_OSX_ARCHITECTURES _apple_architecture_count)
  if(NOT _apple_architecture_count EQUAL 1)
    message(FATAL_ERROR "macOS builds must target exactly one architecture, but CMAKE_OSX_ARCHITECTURES is '${CMAKE_OSX_ARCHITECTURES}'. Intel and universal output are not supported.")
  endif()
  if(NOT CMAKE_OSX_ARCHITECTURES MATCHES "^(arm64|aarch64)$")
    message(FATAL_ERROR "Intel macOS (x86_64-apple-darwin) is not supported. Build for Apple Silicon (aarch64-apple-darwin) instead.")
  endif()
endif()

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_EXPORT_COMPILE_COMMANDS ON)

if(NOT CMAKE_BUILD_TYPE)
  set(CMAKE_BUILD_TYPE Release CACHE STRING "Build type" FORCE)
endif()

# Keep the GNU-style warning and optimization flags for GNU-style drivers.
# MSVC and clang-cl already get warning, optimization and debug defaults from
# CMake; adding GNU flags makes cl.exe reject the compile line.
if(MSVC OR CMAKE_CXX_COMPILER_FRONTEND_VARIANT STREQUAL "MSVC" OR CMAKE_CXX_SIMULATE_ID STREQUAL "MSVC")
  set(CMAKE_CXX_FLAGS "${CMAKE_CXX_FLAGS} /W4")
else()
  set(CMAKE_CXX_FLAGS "${CMAKE_CXX_FLAGS} -Wall -Wextra -Wtype-limits")
  set(CMAKE_CXX_FLAGS_RELEASE "${CMAKE_CXX_FLAGS_RELEASE} -O2")
  set(CMAKE_CXX_FLAGS_DEBUG "${CMAKE_CXX_FLAGS_DEBUG} -g -O0")
endif()

# An explicit arm64 architecture selects the Rust target even on an Intel host.
if(APPLE AND CMAKE_OSX_ARCHITECTURES AND NOT RUST_TARGET_TRIPLE)
  set(RUST_TARGET_TRIPLE "aarch64-apple-darwin")
endif()

# Keep configuration-time rustc probes in the source tree so rustup resolves
# the repository toolchain file when the build directory is out of tree.
if(CMAKE_CROSSCOMPILING AND NOT RUST_TARGET_TRIPLE)
  # Map CMake compiler architecture and platform to the corresponding Rust target triple.
  # Note: CMAKE_C_COMPILER_ARCHITECTURE_ID requires CMake 3.10+, with expanded support in 4.1+.
  if(WIN32)
    if(CMAKE_C_COMPILER_ARCHITECTURE_ID STREQUAL "x64" OR CMAKE_C_COMPILER_ARCHITECTURE_ID STREQUAL "x86_64")
      if(CMAKE_C_COMPILER_ID STREQUAL "GNU")
        set(RUST_TARGET_TRIPLE "x86_64-pc-windows-gnu")
      elseif(CMAKE_C_COMPILER_ID STREQUAL "Clang")
        set(RUST_TARGET_TRIPLE "x86_64-pc-windows-gnullvm")
      elseif(CMAKE_C_COMPILER_ID STREQUAL "MSVC")
        set(RUST_TARGET_TRIPLE "x86_64-pc-windows-msvc")
      endif()
    endif()
  elseif(APPLE)
    if(CMAKE_C_COMPILER_ARCHITECTURE_ID STREQUAL "x86_64")
      message(FATAL_ERROR "Intel macOS (x86_64-apple-darwin) is not supported. Build for Apple Silicon (aarch64-apple-darwin) instead.")
    elseif(CMAKE_C_COMPILER_ARCHITECTURE_ID STREQUAL "arm64" OR CMAKE_C_COMPILER_ARCHITECTURE_ID STREQUAL "aarch64")
      set(RUST_TARGET_TRIPLE "aarch64-apple-darwin")
    endif()
  elseif(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    if(CMAKE_C_COMPILER_ARCHITECTURE_ID STREQUAL "x86_64")
      set(RUST_TARGET_TRIPLE "x86_64-unknown-linux-gnu")
    elseif(CMAKE_C_COMPILER_ARCHITECTURE_ID STREQUAL "aarch64")
      set(RUST_TARGET_TRIPLE "aarch64-unknown-linux-gnu")
    endif()
  endif()

  if(RUST_TARGET_TRIPLE)
    message(STATUS "Cross-compiling: Automatically detected Rust target triple.")
  else()
    message(FATAL_ERROR "Cross-compiling: Failed to detect Rust target triple. Please set RUST_TARGET_TRIPLE manually.")
  endif()
endif()

# Cargo writes every Rust artifact into one target directory. When the caller
# already sets CARGO_TARGET_DIR in the environment, inherit it by default so
# separate CMake build directories reuse compiled Rust dependencies instead of
# rebuilding from scratch; otherwise keep the default inside the build tree.
# A relative value resolves against the build directory so Cargo, Ninja and
# the install rules all name the same absolute path. The cache entry is a
# STRING so CMake keeps the typed value as written.
if(DEFINED ENV{CARGO_TARGET_DIR} AND NOT "$ENV{CARGO_TARGET_DIR}" STREQUAL "")
  set(_lancedb_default_cargo_target_dir "$ENV{CARGO_TARGET_DIR}")
else()
  set(_lancedb_default_cargo_target_dir "${CMAKE_BINARY_DIR}/target")
endif()
set(LANCEDB_CARGO_TARGET_DIR "${_lancedb_default_cargo_target_dir}" CACHE STRING
  "Cargo target directory used by all Rust builds; a relative path resolves against the build directory")
if("${LANCEDB_CARGO_TARGET_DIR}" STREQUAL "")
  message(FATAL_ERROR "LANCEDB_CARGO_TARGET_DIR must name a directory")
endif()
if(NOT IS_ABSOLUTE "${LANCEDB_CARGO_TARGET_DIR}")
  get_filename_component(LANCEDB_CARGO_TARGET_DIR
    "${LANCEDB_CARGO_TARGET_DIR}" ABSOLUTE BASE_DIR "${CMAKE_BINARY_DIR}")
endif()
# CMake writes install-file paths into cmake_install.cmake inside quoted
# strings, where a backslash starts an escape sequence. Normalize the resolved
# directory to CMake slash form on Windows hosts so the imported, install and
# rpath paths stay usable CMake paths; other hosts keep their native path
# characters. This also covers a caller that passes native separators or the
# mixed separator form CI produces.
if(CMAKE_HOST_WIN32)
  string(REPLACE "\\" "/" LANCEDB_CARGO_TARGET_DIR "${LANCEDB_CARGO_TARGET_DIR}")
endif()

set(RUST_TARGET_DIR "${LANCEDB_CARGO_TARGET_DIR}")

if(RUST_TARGET_TRIPLE)
  set(RUST_TARGET_DIR "${RUST_TARGET_DIR}/${RUST_TARGET_TRIPLE}")
  set(RUST_TARGET_OPT --target ${RUST_TARGET_TRIPLE})
else()
  execute_process(
    COMMAND rustc --print host-tuple
    WORKING_DIRECTORY "${CMAKE_SOURCE_DIR}"
    OUTPUT_VARIABLE RUST_TARGET_TRIPLE
    OUTPUT_STRIP_TRAILING_WHITESPACE
  )
endif()

if(APPLE)
  if(RUST_TARGET_TRIPLE STREQUAL "x86_64-apple-darwin")
    message(FATAL_ERROR "Intel macOS (x86_64-apple-darwin) is not supported. Build for Apple Silicon (aarch64-apple-darwin) instead.")
  elseif(RUST_TARGET_TRIPLE AND NOT RUST_TARGET_TRIPLE STREQUAL "aarch64-apple-darwin")
    message(FATAL_ERROR "Unsupported macOS Rust target '${RUST_TARGET_TRIPLE}'. macOS support is Apple Silicon only (aarch64-apple-darwin).")
  endif()

  # With no explicit architecture, use the actual compiler target. This keeps
  # native Apple Silicon working while rejecting an Intel host or compiler.
  if(CMAKE_OSX_ARCHITECTURES)
    set(_apple_compiler_architecture "${CMAKE_OSX_ARCHITECTURES}")
  elseif(CMAKE_C_COMPILER_ARCHITECTURE_ID)
    set(_apple_compiler_architecture "${CMAKE_C_COMPILER_ARCHITECTURE_ID}")
  else()
    set(_apple_compiler_architecture "${CMAKE_SYSTEM_PROCESSOR}")
  endif()
  if(NOT _apple_compiler_architecture MATCHES "^(arm64|aarch64)$")
    message(FATAL_ERROR "macOS compiler architecture '${_apple_compiler_architecture}' does not match the supported Apple Silicon Rust target. Set CMAKE_OSX_ARCHITECTURES=arm64 or build on Apple Silicon.")
  endif()
endif()

if (CMAKE_BUILD_TYPE STREQUAL "Debug")
  set(RUST_TARGET_DIR "${RUST_TARGET_DIR}/debug")
  set(RUST_BUILD_TYPE "")
else()
  set(RUST_TARGET_DIR "${RUST_TARGET_DIR}/release")
  set(RUST_BUILD_TYPE "--release")
endif()
option(BUILD_SHARED_LIBS "Build shared library (OFF for static)" ON)

set(STATIC_LIB_PATH "${RUST_TARGET_DIR}/${CMAKE_STATIC_LIBRARY_PREFIX}lancedb${CMAKE_STATIC_LIBRARY_SUFFIX}")
set(SHARED_LIB_PATH "${RUST_TARGET_DIR}/${CMAKE_SHARED_LIBRARY_PREFIX}lancedb${CMAKE_SHARED_LIBRARY_SUFFIX}")
set(LANCEDB_STATIC_LIBRARY_NAME "${CMAKE_STATIC_LIBRARY_PREFIX}lancedb${CMAKE_STATIC_LIBRARY_SUFFIX}")
set(LANCEDB_SHARED_LIBRARY_NAME "${CMAKE_SHARED_LIBRARY_PREFIX}lancedb${CMAKE_SHARED_LIBRARY_SUFFIX}")
if(WIN32)
  set(SHARED_LIB_PATH "${RUST_TARGET_DIR}/lancedb${CMAKE_SHARED_LIBRARY_SUFFIX}")
  set(LANCEDB_SHARED_LIBRARY_NAME "lancedb${CMAKE_SHARED_LIBRARY_SUFFIX}")
  if(MSVC)
    # Rust names its MSVC import library after the DLL: lancedb.dll.lib.
    set(IMPORT_LIB_PATH "${RUST_TARGET_DIR}/lancedb${CMAKE_SHARED_LIBRARY_SUFFIX}.lib")
    set(LANCEDB_IMPORT_LIBRARY_NAME "lancedb${CMAKE_SHARED_LIBRARY_SUFFIX}.lib")
  else()
    set(IMPORT_LIB_PATH "${RUST_TARGET_DIR}/${CMAKE_IMPORT_LIBRARY_PREFIX}lancedb${CMAKE_IMPORT_LIBRARY_SUFFIX}")
    set(LANCEDB_IMPORT_LIBRARY_NAME "${CMAKE_IMPORT_LIBRARY_PREFIX}lancedb${CMAKE_IMPORT_LIBRARY_SUFFIX}")
  endif()
endif()

if(WIN32 OR APPLE)
  set(LANCEDB_INSTALLED_SHARED_LIBRARY_NAME "${LANCEDB_SHARED_LIBRARY_NAME}")
else()
  set(LANCEDB_INSTALLED_SHARED_LIBRARY_NAME "${LANCEDB_SHARED_LIBRARY_NAME}.${LANCEDB_SOVERSION}")
endif()

if(BUILD_SHARED_LIBS)
  set(LANCEDB_LIB_PATHS "${SHARED_LIB_PATH}")
  if(WIN32)
    list(APPEND LANCEDB_LIB_PATHS "${IMPORT_LIB_PATH}")
  endif()
else()
  set(LANCEDB_LIB_PATHS "${STATIC_LIB_PATH}")
endif()

# Cargo always builds the cdylib beside the selected static archive. Linux
# consumers linked in the build tree record the versioned SONAME, so create the
# matching alias there as part of the rust-lib command and output graph.
set(LANCEDB_BUILD_OUTPUTS ${LANCEDB_LIB_PATHS})
set(LANCEDB_ALIAS_COMMAND)
if(UNIX AND NOT APPLE)
  set(LANCEDB_BUILD_SONAME_ALIAS
    "${RUST_TARGET_DIR}/${LANCEDB_INSTALLED_SHARED_LIBRARY_NAME}")
  list(APPEND LANCEDB_BUILD_OUTPUTS "${LANCEDB_BUILD_SONAME_ALIAS}")
  set(LANCEDB_ALIAS_COMMAND
    COMMAND ${CMAKE_COMMAND}
      "-DBUILD_DIR=${RUST_TARGET_DIR}"
      "-DLIBRARY_NAME=${LANCEDB_SHARED_LIBRARY_NAME}"
      "-DALIAS_NAME=${LANCEDB_INSTALLED_SHARED_LIBRARY_NAME}"
      -P "${CMAKE_CURRENT_SOURCE_DIR}/cmake/SyncLibraryAlias.cmake")
endif()

option(BUILD_EXAMPLES "Build examples" OFF)
option(BUILD_ASIO_COROUTINE_EXAMPLE "Build the Boost.Asio coroutine example" OFF)
option(BUILD_DOCS "Build documentation" OFF)
option(BUILD_TESTS "Build tests" OFF)
option(BUILD_CONSUMER_TEST "Build the standalone package consumer smoke test" OFF)

find_package(Threads REQUIRED)
if (BUILD_EXAMPLES OR BUILD_TESTS)
  find_package(Arrow REQUIRED)
  foreach(_TARGET Arrow::arrow_shared arrow_shared Arrow::arrow_static arrow_static)
    if(TARGET ${_TARGET})
      set(ARROW_LIBRARIES ${_TARGET})
      break()
    endif()
  endforeach()
  if(NOT ARROW_LIBRARIES)
    message(FATAL_ERROR "Arrow package found but no arrow_shared or arrow_static targets exist")
  endif()
endif()

include(cmake/ProbeRustNativeLibs.cmake)

# Make pkg-config relocatable when the install layout is relative. The prefix
# is derived from the .pc file location, so a staged or relocated installation
# still reports its own directories.
if(IS_ABSOLUTE "${CMAKE_INSTALL_LIBDIR}")
  set(LANCEDB_PKGCONFIG_PREFIX "${CMAKE_INSTALL_PREFIX}")
  set(LANCEDB_PKGCONFIG_LIBDIR "${CMAKE_INSTALL_LIBDIR}")
else()
  file(RELATIVE_PATH LANCEDB_PKGCONFIG_PREFIX_REL
    "${CMAKE_INSTALL_FULL_LIBDIR}/pkgconfig"
    "${CMAKE_INSTALL_PREFIX}")
  set(LANCEDB_PKGCONFIG_PREFIX "\${pcfiledir}/${LANCEDB_PKGCONFIG_PREFIX_REL}")
  set(LANCEDB_PKGCONFIG_LIBDIR "\${prefix}/${CMAKE_INSTALL_LIBDIR}")
endif()
if(IS_ABSOLUTE "${CMAKE_INSTALL_INCLUDEDIR}")
  set(LANCEDB_PKGCONFIG_INCLUDEDIR "${CMAKE_INSTALL_INCLUDEDIR}")
else()
  set(LANCEDB_PKGCONFIG_INCLUDEDIR "\${prefix}/${CMAKE_INSTALL_INCLUDEDIR}")
endif()

configure_file(lancedb.pc.in "${CMAKE_BINARY_DIR}/lancedb.pc" @ONLY)

# Linker metadata is part of the built artifact, not only the release
# workflow. Linux records the versioned SONAME and macOS records an @rpath
# install name so local installs and prebuilt packages resolve the same way.
set(LANCEDB_RUST_LINK_ARGS)
set(LANCEDB_EXPORT_VERIFY_TARGET "")
if(BUILD_SHARED_LIBS)
  if(WIN32 AND MSVC AND CMAKE_HOST_WIN32)
    set(LANCEDB_EXPORT_VERIFY_TARGET "windows")
    list(APPEND LANCEDB_RUST_LINK_ARGS
      "-C" "linker=${CMAKE_CURRENT_SOURCE_DIR}/cmake/export-linker.cmd")
  elseif(APPLE)
    set(LANCEDB_EXPORT_VERIFY_TARGET "darwin")
    list(APPEND LANCEDB_RUST_LINK_ARGS
      "-C" "linker=${CMAKE_CURRENT_SOURCE_DIR}/cmake/export-linker.sh")
  elseif(UNIX)
    set(LANCEDB_EXPORT_VERIFY_TARGET "linux")
    list(APPEND LANCEDB_RUST_LINK_ARGS
      "-C" "linker=${CMAKE_CURRENT_SOURCE_DIR}/cmake/export-linker.sh")
  endif()
endif()
if(APPLE)
  list(APPEND LANCEDB_RUST_LINK_ARGS
    "-C" "link-arg=-Wl,-install_name,@rpath/${LANCEDB_SHARED_LIBRARY_NAME}")
elseif(UNIX)
  list(APPEND LANCEDB_RUST_LINK_ARGS
    "-C" "link-arg=-Wl,-soname,${LANCEDB_INSTALLED_SHARED_LIBRARY_NAME}")
endif()

# rust-lib target
# When building shared libraries, skip archiving the large staticlib unless
# static builds are requested.
set(LANCEDB_RUST_CRATE_TYPE_OPT)
if(BUILD_SHARED_LIBS)
  set(LANCEDB_RUST_CRATE_TYPE_OPT --crate-type cdylib)
endif()
set(CARGO_BUILD_COMMAND cargo rustc ${RUST_BUILD_TYPE} ${RUST_TARGET_OPT} --package lancedb-c --lib ${LANCEDB_RUST_CRATE_TYPE_OPT} --target-dir "${LANCEDB_CARGO_TARGET_DIR}")
if(LANCEDB_RUST_LINK_ARGS)
  list(APPEND CARGO_BUILD_COMMAND -- ${LANCEDB_RUST_LINK_ARGS})
endif()
# The resolved version changes the embedded runtime string. Pass it as a
# private build variable so a cached Cargo build rebuilds when it changes.
set(CARGO_BUILD_COMMAND ${CMAKE_COMMAND} -E env "LANCEDB_BUILD_VERSION=${LANCEDB_VERSION}" ${CARGO_BUILD_COMMAND})
add_custom_target(rust-lib ALL
  COMMAND ${CARGO_BUILD_COMMAND}
  ${LANCEDB_ALIAS_COMMAND}
  WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
  COMMENT "Building Rust library..."
  BYPRODUCTS ${LANCEDB_BUILD_OUTPUTS}
)

# lancedb target
if(BUILD_SHARED_LIBS)
  add_library(lancedb SHARED IMPORTED)
  set_target_properties(lancedb PROPERTIES
    IMPORTED_LOCATION "${SHARED_LIB_PATH}"
    IMPORTED_IMPLIB "${IMPORT_LIB_PATH}"
  )
else()
  add_library(lancedb STATIC IMPORTED)
  set_target_properties(lancedb PROPERTIES
    IMPORTED_LOCATION "${STATIC_LIB_PATH}"
  )
  set_property(TARGET lancedb PROPERTY
    INTERFACE_LINK_LIBRARIES ${LANCEDB_NATIVE_STATIC_LIBS})
endif()
add_dependencies(lancedb rust-lib)


if(BUILD_EXAMPLES)
  # simple example
  add_executable(simple examples/simple.cpp)
  target_link_libraries(simple
    lancedb
    Threads::Threads
    ${ARROW_LIBRARIES}
  )
  target_include_directories(simple
    PRIVATE ${ARROW_INCLUDE_DIRS}
    PRIVATE ${LANCEDB_GENERATED_INCLUDE_DIR}
  )
  target_compile_options(simple PRIVATE ${ARROW_CFLAGS_OTHER})
  set_target_properties(simple PROPERTIES
    BUILD_RPATH ${RUST_TARGET_DIR}
  )

  # full example
  add_executable(full examples/full.cpp)
  target_link_libraries(full
    lancedb
    Threads::Threads
    ${ARROW_LIBRARIES}
  )
  target_include_directories(full
    PRIVATE ${ARROW_INCLUDE_DIRS}
    PRIVATE ${LANCEDB_GENERATED_INCLUDE_DIR}
  )
  target_compile_options(full PRIVATE ${ARROW_CFLAGS_OTHER})
  set_target_properties(full PROPERTIES
    BUILD_RPATH ${RUST_TARGET_DIR}
  )

  # s3 storage example
  add_executable(s3 examples/s3.cpp)
  target_link_libraries(s3
    lancedb
    Threads::Threads
    ${ARROW_LIBRARIES}
  )
  target_include_directories(s3
    PRIVATE ${ARROW_INCLUDE_DIRS}
    PRIVATE ${LANCEDB_GENERATED_INCLUDE_DIR}
  )
  target_compile_options(s3 PRIVATE ${ARROW_CFLAGS_OTHER})
  set_target_properties(s3 PROPERTIES
    BUILD_RPATH ${RUST_TARGET_DIR}
  )

  # external_provider helper crate (provides external_object_store_provider_create)
  # Share the CMake-resolved build version with the provider build so an
  # environment change does not make the lancedb-c build script stale.
  set(EXT_PROVIDER_CARGO_CMD ${CMAKE_COMMAND} -E env "LANCEDB_BUILD_VERSION=${LANCEDB_VERSION}" cargo build ${RUST_BUILD_TYPE} ${RUST_TARGET_OPT} --package lancedb-external-provider --target-dir "${LANCEDB_CARGO_TARGET_DIR}")
  if(WIN32)
    set(EXT_PROVIDER_SHARED_PATH "${RUST_TARGET_DIR}/lancedb_external_provider${CMAKE_SHARED_LIBRARY_SUFFIX}")
    set(EXT_PROVIDER_IMPORT_PATH "${RUST_TARGET_DIR}/${CMAKE_IMPORT_LIBRARY_PREFIX}lancedb_external_provider${CMAKE_IMPORT_LIBRARY_SUFFIX}")
  else()
    set(EXT_PROVIDER_SHARED_PATH "${RUST_TARGET_DIR}/${CMAKE_SHARED_LIBRARY_PREFIX}lancedb_external_provider${CMAKE_SHARED_LIBRARY_SUFFIX}")
  endif()
  if(WIN32)
    set(EXT_PROVIDER_LIB_PATHS "${EXT_PROVIDER_SHARED_PATH}" "${EXT_PROVIDER_IMPORT_PATH}")
  else()
    set(EXT_PROVIDER_LIB_PATHS "${EXT_PROVIDER_SHARED_PATH}")
  endif()
  add_custom_target(external-provider-lib
    COMMAND ${EXT_PROVIDER_CARGO_CMD}
    WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
    COMMENT "Building external provider Rust crate..."
    BYPRODUCTS ${EXT_PROVIDER_LIB_PATHS}
  )
  add_library(lancedb_external_provider SHARED IMPORTED)
  set_target_properties(lancedb_external_provider PROPERTIES
    IMPORTED_LOCATION "${EXT_PROVIDER_SHARED_PATH}"
    IMPORTED_IMPLIB "${EXT_PROVIDER_IMPORT_PATH}"
  )
  add_dependencies(external-provider-lib rust-lib)
  add_dependencies(lancedb_external_provider external-provider-lib)

  # lancedb registry example
  add_executable(lancedb_registry examples/lancedb_registry.cpp)
  target_link_libraries(lancedb_registry
    lancedb
    lancedb_external_provider
    Threads::Threads
    ${ARROW_LIBRARIES}
  )
  target_include_directories(lancedb_registry
    PRIVATE ${ARROW_INCLUDE_DIRS}
    PRIVATE ${LANCEDB_GENERATED_INCLUDE_DIR}
  )
  target_compile_options(lancedb_registry PRIVATE ${ARROW_CFLAGS_OTHER})
  set_target_properties(lancedb_registry PROPERTIES
    BUILD_RPATH ${RUST_TARGET_DIR}
  )

  set(LANCEDB_EXAMPLE_TARGETS simple full s3 lancedb_registry)

  # asio spawn coroutine example. Boost is optional, so it has its own option
  # instead of making every BUILD_EXAMPLES build install Boost.
  if(BUILD_ASIO_COROUTINE_EXAMPLE)
    find_package(Boost REQUIRED COMPONENTS coroutine context)
    add_executable(asio_coroutine examples/asio_coroutine.cpp)
    target_link_libraries(asio_coroutine
      lancedb
      Threads::Threads
      ${ARROW_LIBRARIES}
      Boost::coroutine
      Boost::context
    )
    target_include_directories(asio_coroutine
      PRIVATE ${ARROW_INCLUDE_DIRS}
      PRIVATE ${LANCEDB_GENERATED_INCLUDE_DIR}
    )
    target_compile_options(asio_coroutine PRIVATE ${ARROW_CFLAGS_OTHER})
    set_target_properties(asio_coroutine PROPERTIES
      BUILD_RPATH ${RUST_TARGET_DIR}
    )
    list(APPEND LANCEDB_EXAMPLE_TARGETS asio_coroutine)
  endif()

  add_custom_target(examples DEPENDS ${LANCEDB_EXAMPLE_TARGETS})
endif()

if(BUILD_DOCS)
  # Find Doxygen
  find_package(Doxygen REQUIRED)

  # Find Sphinx
  find_program(SPHINX_EXECUTABLE
    NAMES sphinx-build
    DOC "Sphinx documentation generator"
  )

  if(NOT SPHINX_EXECUTABLE)
    message(FATAL_ERROR "Sphinx not found. Install with: pip install sphinx sphinx-rtd-theme breathe")
  endif()

  # Doxygen target - generates XML from header files
  set(DOXYGEN_INPUT_DIR ${LANCEDB_GENERATED_INCLUDE_DIR}/lancedb.h)
  set(DOXYGEN_OUTPUT_DIR ${CMAKE_CURRENT_BINARY_DIR}/xml)
  set(DOXYFILE_IN ${CMAKE_CURRENT_SOURCE_DIR}/Doxyfile)
  set(DOXYFILE_OUT ${CMAKE_CURRENT_BINARY_DIR}/Doxyfile)

  # Configure Doxyfile to use build directory for output
  configure_file(${DOXYFILE_IN} ${DOXYFILE_OUT} @ONLY)

  add_custom_target(doxygen
    COMMAND ${DOXYGEN_EXECUTABLE} ${DOXYFILE_OUT}
    WORKING_DIRECTORY ${CMAKE_CURRENT_BINARY_DIR}
    COMMENT "Generating Doxygen XML..."
    VERBATIM
  )

  # Sphinx target - builds HTML documentation
  set(SPHINX_SOURCE ${CMAKE_CURRENT_SOURCE_DIR}/docs)
  set(SPHINX_BUILD ${CMAKE_CURRENT_BINARY_DIR}/docs/html)

  # Sphinx normally resolves the version itself. CMake passes its
  # configure-time result through a private variable so a later build-time
  # LANCEDB_VERSION cannot change the docs, while standalone Sphinx keeps the
  # strict public override path.
  add_custom_target(docs
    COMMAND ${CMAKE_COMMAND} -E env DOXYGEN_XML_DIR=${DOXYGEN_OUTPUT_DIR}
      LANCEDB_RESOLVED_VERSION=${LANCEDB_VERSION}
      ${SPHINX_EXECUTABLE} -b html
      -W --keep-going
      ${SPHINX_SOURCE} ${SPHINX_BUILD}
    WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
    DEPENDS doxygen
    COMMENT "Building HTML documentation with Sphinx..."
    VERBATIM
  )
endif()

if(BUILD_TESTS)
  # Find or fetch Catch2 v2
  find_package(Catch2 2 QUIET)

  if(NOT Catch2_FOUND)
    message(STATUS "Catch2 not found, fetching from GitHub...")
    include(FetchContent)
    FetchContent_Declare(
      Catch2
      GIT_REPOSITORY https://github.com/catchorg/Catch2.git
      GIT_TAG        v2.13.10
      GIT_SHALLOW    TRUE
    )
    FetchContent_MakeAvailable(Catch2)
  endif()

  # test_main.cpp defines CATCH_CONFIG_MAIN, so compiling it into one shared
  # static library keeps the Catch2 implementation out of every test
  # executable. test_common.cpp is shared the same way. Suites link this
  # support library and add only their own sources.
  add_library(lancedb_test_support STATIC
    tests/test_main.cpp
    tests/test_common.cpp
  )
  target_link_libraries(lancedb_test_support
    PUBLIC
    Catch2::Catch2
    Threads::Threads
    ${ARROW_LIBRARIES}
  )
  target_include_directories(lancedb_test_support
    PUBLIC
    ${ARROW_INCLUDE_DIRS}
    ${LANCEDB_GENERATED_INCLUDE_DIR}
    ${CMAKE_CURRENT_SOURCE_DIR}/tests
  )
  target_compile_options(lancedb_test_support PUBLIC ${ARROW_CFLAGS_OTHER})

  # Create a Catch2 test executable from the shared support library and
  # register it with CTest. VALGRIND routes a suite through Valgrind when it
  # is installed; suites whose index or query work is too slow under Valgrind
  # stay plain. A suite named lancedb_<suite>_tests writes valgrind_<suite>.txt
  # so the CI diagnostics glob keeps working. NO_PROXY exempts loopback
  # traffic for suites that start local HTTP servers.
  function(lancedb_add_test name)
    cmake_parse_arguments(ARG "VALGRIND;NO_PROXY" "" "" ${ARGN})
    if(NOT ARG_UNPARSED_ARGUMENTS)
      message(FATAL_ERROR "lancedb_add_test(${name}) requires at least one source file")
    endif()

    add_executable(${name} ${ARG_UNPARSED_ARGUMENTS})
    # The support archive must precede lancedb: GNU ld scans static archives
    # once, and test_common.cpp.o is pulled from it with lancedb_* references
    # that a scan of liblancedb.a before that point cannot resolve.
    target_link_libraries(${name}
      PRIVATE
      lancedb_test_support
      lancedb
    )
    set_target_properties(${name} PROPERTIES
      BUILD_RPATH ${RUST_TARGET_DIR}
    )

    # C_STANDARD is a target property. Apply strict C17 only to the suites
    # that compile the C consumer helper; the C++ sources keep the global
    # C++ standard and every other target keeps its existing flags.
    foreach(source IN LISTS ARG_UNPARSED_ARGUMENTS)
      if(source MATCHES "[.]c$")
        set_target_properties(${name} PROPERTIES
          C_STANDARD 17
          C_STANDARD_REQUIRED ON
          C_EXTENSIONS OFF
        )
      endif()
    endforeach()

    if(ARG_VALGRIND AND VALGRIND_EXECUTABLE)
      # Fail on definite and possible leaks; known false positives are in
      # valgrind.supp.
      string(REGEX REPLACE "^lancedb_" "" valgrind_log_name "${name}")
      string(REGEX REPLACE "_tests$" "" valgrind_log_name "${valgrind_log_name}")
      add_test(NAME ${name}
        COMMAND ${VALGRIND_EXECUTABLE}
          --tool=memcheck
          --leak-check=full
          --show-leak-kinds=definite,possible
          --errors-for-leak-kinds=definite,possible
          --track-origins=yes
          # The default 12 frames cut an unoptimized Rust stack short of the
          # frames valgrind.supp matches on.
          --num-callers=40
          --error-exitcode=1
          --log-file=${CMAKE_BINARY_DIR}/valgrind_${valgrind_log_name}.txt
          --suppressions=${CMAKE_CURRENT_SOURCE_DIR}/valgrind.supp
          $<TARGET_FILE:${name}>
      )
    else()
      add_test(NAME ${name} COMMAND $<TARGET_FILE:${name}>)
    endif()

    if(ARG_NO_PROXY)
      set_tests_properties(${name} PROPERTIES
        ENVIRONMENT "NO_PROXY=127.0.0.1;no_proxy=127.0.0.1"
      )
    endif()
  endfunction()

  # Enable CTest and locate Valgrind before registering the suites.
  enable_testing()
  find_program(VALGRIND_EXECUTABLE valgrind)
  if(VALGRIND_EXECUTABLE)
    message(STATUS "Valgrind found: ${VALGRIND_EXECUTABLE}")
  else()
    message(WARNING "Valgrind not found, running tests without memory checking")
  endif()

  # Connection and table tests use loopback HTTP servers for remote client
  # configuration and branch operations.
  lancedb_add_test(lancedb_connection_tests VALGRIND NO_PROXY
    tests/test_connection.cpp
  )
  lancedb_add_test(lancedb_table_tests VALGRIND NO_PROXY
    tests/test_c_enum_inputs.c
    tests/test_branch_diff.cpp
    tests/test_table.cpp
  )
  lancedb_add_test(lancedb_table_meta_tests VALGRIND
    tests/test_table_meta.cpp
  )
  lancedb_add_test(lancedb_delta_tests VALGRIND
    tests/test_delta_enum_inputs.c
    tests/test_delta.cpp
  )
  lancedb_add_test(lancedb_index_tests VALGRIND
    tests/test_c_enum_inputs.c
    tests/test_index.cpp
    tests/test_index_info.cpp
    tests/test_index_stats.cpp
  )

  lancedb_add_test(lancedb_query_tests VALGRIND
    tests/test_query.cpp
  )
  lancedb_add_test(lancedb_df_query_tests VALGRIND
    tests/test_c_enum_inputs.c
    tests/test_df_query.cpp
  )
  lancedb_add_test(lancedb_json_tests VALGRIND
    tests/test_json.cpp
  )
  # Arrow C Stream import and ownership tests run under valgrind like the other
  # lifecycle-sensitive suites.
  lancedb_add_test(lancedb_arrow_stream_tests VALGRIND
    tests/test_arrow_stream.cpp
  )

  # Vector index, vector query and full-text suites run without Valgrind:
  # index and query work is too slow under it. Registering them last keeps the
  # CTest numeric order identical to the previous per-suite registration.
  lancedb_add_test(lancedb_vector_index_tests
    tests/test_vector_index.cpp
    tests/test_vector_index_stats.cpp
  )
  lancedb_add_test(lancedb_vector_query_tests
    tests/test_c_enum_inputs.c
    tests/test_vector_query.cpp
  )
  lancedb_add_test(lancedb_fts_tests
    tests/test_c_enum_inputs.c
    tests/test_fts.cpp
  )
endif()

# Compile and run the public header with a strict C17 consumer. The source has
# no C++ dependencies, so this catches C-incompatible header changes and C ABI
# failures that the C++ tests cannot see. BUILD_CONSUMER_TEST lets platform CI
# exercise this check without enabling the Catch2 C++ test suite.
if(BUILD_TESTS OR BUILD_CONSUMER_TEST)
  enable_testing()

  add_executable(lancedb_c17_consumer tests/c17_consumer.c)
  target_link_libraries(lancedb_c17_consumer
    PRIVATE
    lancedb
    Threads::Threads
  )
  target_include_directories(lancedb_c17_consumer
    PRIVATE ${LANCEDB_GENERATED_INCLUDE_DIR}
  )
  target_compile_options(lancedb_c17_consumer PRIVATE
    $<$<C_COMPILER_ID:GNU,Clang,AppleClang>:-Wall;-Wextra;-Werror;-pedantic>
    $<$<C_COMPILER_ID:MSVC>:/W4;/WX>
  )
  set_target_properties(lancedb_c17_consumer PROPERTIES
    C_STANDARD 17
    C_STANDARD_REQUIRED ON
    C_EXTENSIONS OFF
    BUILD_RPATH ${RUST_TARGET_DIR}
  )

  # Compile the same strict C17 consumer against the checked-in header. The
  # source header must stay usable directly, without a CMake or packaging step.
  add_library(lancedb_source_header_c17 OBJECT tests/c17_consumer.c)
  target_include_directories(lancedb_source_header_c17
    PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/include
  )
  target_compile_options(lancedb_source_header_c17 PRIVATE
    $<$<C_COMPILER_ID:GNU,Clang,AppleClang>:-Wall;-Wextra;-Werror;-pedantic>
    $<$<C_COMPILER_ID:MSVC>:/W4;/WX>
  )
  set_target_properties(lancedb_source_header_c17 PROPERTIES
    C_STANDARD 17
    C_STANDARD_REQUIRED ON
    C_EXTENSIONS OFF
  )

  # Link the user-facing C17 example against the generated header and the
  # built library. It is a compile and link check, not a second runtime suite.
  add_executable(lancedb_c17_example examples/hello.c)
  target_link_libraries(lancedb_c17_example
    PRIVATE
    lancedb
    Threads::Threads
  )
  target_include_directories(lancedb_c17_example
    PRIVATE ${LANCEDB_GENERATED_INCLUDE_DIR}
  )
  target_compile_options(lancedb_c17_example PRIVATE
    $<$<C_COMPILER_ID:GNU,Clang,AppleClang>:-Wall;-Wextra;-Werror;-pedantic>
    $<$<C_COMPILER_ID:MSVC>:/W4;/WX>
  )
  set_target_properties(lancedb_c17_example PROPERTIES
    C_STANDARD 17
    C_STANDARD_REQUIRED ON
    C_EXTENSIONS OFF
    BUILD_RPATH ${RUST_TARGET_DIR}
  )

  set(_c17_ctest_config_args)
  if(CMAKE_CONFIGURATION_TYPES)
    set(_c17_ctest_config_args -C $<CONFIG>)
  endif()

  add_custom_target(check-c17
    COMMAND ${CMAKE_CTEST_COMMAND}
      --test-dir ${CMAKE_CURRENT_BINARY_DIR}
      ${_c17_ctest_config_args}
      -R "^lancedb_c17_consumer$"
      --output-on-failure
      --no-tests=error
    DEPENDS lancedb_c17_consumer lancedb_source_header_c17 lancedb_c17_example
    COMMENT "Checking the public header with a strict C17 consumer..."
    VERBATIM
  )

  add_test(NAME lancedb_c17_consumer
    COMMAND $<TARGET_FILE:lancedb_c17_consumer>
      ${CMAKE_CURRENT_BINARY_DIR}/c17-consumer-db
  )

  if(BUILD_CONSUMER_TEST)
    add_executable(package_consumer tests/package_consumer.cpp)
    target_link_libraries(package_consumer PRIVATE lancedb Threads::Threads)
    target_include_directories(package_consumer PRIVATE ${LANCEDB_GENERATED_INCLUDE_DIR})
    set_target_properties(package_consumer PROPERTIES BUILD_RPATH ${RUST_TARGET_DIR})
    add_test(NAME package_consumer
      COMMAND package_consumer "${CMAKE_BINARY_DIR}/package-consumer-db")
  endif()

  if(WIN32 AND BUILD_SHARED_LIBS)
    # The DLL stays in the Rust target directory; put it on the test PATH
    # instead of adding a second DLL staging step.
    set(_consumer_tests lancedb_c17_consumer)
    if(BUILD_CONSUMER_TEST)
      list(APPEND _consumer_tests package_consumer)
    endif()
    set_tests_properties(${_consumer_tests} PROPERTIES
      ENVIRONMENT_MODIFICATION "PATH=path_list_prepend:${RUST_TARGET_DIR}"
    )
  endif()
endif()

add_custom_target(clean-all
  COMMAND ${CMAKE_COMMAND} --build ${CMAKE_BINARY_DIR} --target clean
  COMMAND cargo clean --target-dir "${LANCEDB_CARGO_TARGET_DIR}"
  WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
  COMMENT "Cleaning all build artifacts..."
)

# Check target for code quality
add_custom_target(check
  COMMAND cargo fmt --check
  COMMAND cargo clippy --all-targets -- -D warnings
  WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
  COMMENT "Running Rust formatting and linting checks..."
)

# The public header is hand-written. Generate declarations from the Rust FFI
# with the pinned cbindgen and compare them with clang's view of both headers.
find_program(PYTHON3_EXECUTABLE NAMES python3 python)
add_custom_target(check-abi
  COMMAND ${PYTHON3_EXECUTABLE}
    ${CMAKE_CURRENT_SOURCE_DIR}/.github/scripts/check_abi.py
    --repo ${CMAKE_CURRENT_SOURCE_DIR}
    --self-test
  COMMAND ${PYTHON3_EXECUTABLE}
    ${CMAKE_CURRENT_SOURCE_DIR}/.github/scripts/check_abi.py
    --repo ${CMAKE_CURRENT_SOURCE_DIR}
    --target x86_64-pc-windows-msvc
    --self-test
  WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
  COMMENT "Checking public C declarations against the Rust FFI..."
  VERBATIM
)

# Install
set(LANCEDB_CONFIG_INSTALL_CMAKEDIR "${CMAKE_INSTALL_LIBDIR}/cmake/lancedb")
set(LANCEDB_CONFIG_SHARED ${BUILD_SHARED_LIBS})
if(BUILD_SHARED_LIBS)
  set(LANCEDB_CONFIG_SHARED_LIBRARY "${LANCEDB_INSTALLED_SHARED_LIBRARY_NAME}")
  if(WIN32)
    set(LANCEDB_CONFIG_IMPORT_LIBRARY "${LANCEDB_IMPORT_LIBRARY_NAME}")
  endif()
else()
  set(LANCEDB_CONFIG_STATIC_LIBRARY "${LANCEDB_STATIC_LIBRARY_NAME}")
endif()
set(LANCEDB_CONFIG_LINK_LIBRARIES "Threads::Threads")
if(NOT BUILD_SHARED_LIBS AND LANCEDB_NATIVE_STATIC_LIBS)
  list(APPEND LANCEDB_CONFIG_LINK_LIBRARIES ${LANCEDB_NATIVE_STATIC_LIBS})
endif()
configure_package_config_file(
  "${CMAKE_CURRENT_SOURCE_DIR}/cmake/lancedbConfig.cmake.in"
  "${CMAKE_BINARY_DIR}/lancedbConfig.cmake"
  INSTALL_DESTINATION "${LANCEDB_CONFIG_INSTALL_CMAKEDIR}"
  PATH_VARS CMAKE_INSTALL_BINDIR CMAKE_INSTALL_LIBDIR CMAKE_INSTALL_INCLUDEDIR
)
if(PROJECT_VERSION_MAJOR EQUAL 0)
  set(LANCEDB_CONFIG_VERSION_COMPATIBILITY SameMinorVersion)
else()
  set(LANCEDB_CONFIG_VERSION_COMPATIBILITY SameMajorVersion)
endif()
set(LANCEDB_CONFIG_VERSION_BASE
  "${CMAKE_BINARY_DIR}/lancedbConfigVersion.base.cmake")
write_basic_package_version_file(
  "${LANCEDB_CONFIG_VERSION_BASE}"
  VERSION "${LANCEDB_VERSION}"
  COMPATIBILITY "${LANCEDB_CONFIG_VERSION_COMPATIBILITY}"
)
# CMake cannot parse prerelease syntax in a version request, so its numeric
# comparison would accept 0.1.0 for 0.1.0-preview.1. Keep the generated stable,
# EXACT, range and architecture checks, but reject every numeric request against
# a prerelease package before those checks run.
file(READ "${LANCEDB_CONFIG_VERSION_BASE}" LANCEDB_CONFIG_VERSION_BASE_CONTENT)
set(LANCEDB_CONFIG_VERSION_PRERELEASE_GUARD
"# Reject numeric requirements against a prerelease package.
set(PACKAGE_VERSION \"${LANCEDB_VERSION}\")
if(PACKAGE_VERSION MATCHES \"^[0-9]+[.][0-9]+[.][0-9]+-\")
  if(PACKAGE_FIND_VERSION)
    set(PACKAGE_VERSION_COMPATIBLE FALSE)
    set(PACKAGE_VERSION_EXACT FALSE)
    return()
  endif()
endif()
")
file(WRITE "${CMAKE_BINARY_DIR}/lancedbConfigVersion.cmake"
  "${LANCEDB_CONFIG_VERSION_PRERELEASE_GUARD}\n${LANCEDB_CONFIG_VERSION_BASE_CONTENT}")
file(REMOVE "${LANCEDB_CONFIG_VERSION_BASE}")

if(BUILD_SHARED_LIBS)
  if(WIN32)
    install(FILES "${SHARED_LIB_PATH}"
      DESTINATION "${CMAKE_INSTALL_BINDIR}"
      RENAME "${LANCEDB_SHARED_LIBRARY_NAME}"
      PERMISSIONS OWNER_READ OWNER_WRITE OWNER_EXECUTE GROUP_READ GROUP_EXECUTE WORLD_READ WORLD_EXECUTE)
    install(FILES "${IMPORT_LIB_PATH}"
      DESTINATION "${CMAKE_INSTALL_LIBDIR}"
      RENAME "${LANCEDB_IMPORT_LIBRARY_NAME}")
  elseif(APPLE)
    install(FILES "${SHARED_LIB_PATH}"
      DESTINATION "${CMAKE_INSTALL_LIBDIR}"
      RENAME "${LANCEDB_INSTALLED_SHARED_LIBRARY_NAME}"
      PERMISSIONS OWNER_READ OWNER_WRITE OWNER_EXECUTE GROUP_READ GROUP_EXECUTE WORLD_READ WORLD_EXECUTE)
  else()
    install(FILES "${SHARED_LIB_PATH}"
      DESTINATION "${CMAKE_INSTALL_LIBDIR}"
      RENAME "${LANCEDB_INSTALLED_SHARED_LIBRARY_NAME}"
      PERMISSIONS OWNER_READ OWNER_WRITE OWNER_EXECUTE GROUP_READ GROUP_EXECUTE WORLD_READ WORLD_EXECUTE)

    # Keep the unversioned linker name used by -llancedb and existing package
    # consumers, while the SONAME points at the versioned file.
    if(IS_ABSOLUTE "${CMAKE_INSTALL_LIBDIR}")
      set(LANCEDB_INSTALL_LIBDIR_EXPR "\$ENV{DESTDIR}${CMAKE_INSTALL_LIBDIR}")
    else()
      set(LANCEDB_INSTALL_LIBDIR_EXPR "\$ENV{DESTDIR}\${CMAKE_INSTALL_PREFIX}/${CMAKE_INSTALL_LIBDIR}")
    endif()
    install(CODE "
      set(_lancedb_libdir \"${LANCEDB_INSTALL_LIBDIR_EXPR}\")
      file(REMOVE \"\${_lancedb_libdir}/${LANCEDB_SHARED_LIBRARY_NAME}\")
      file(CREATE_LINK \"${LANCEDB_INSTALLED_SHARED_LIBRARY_NAME}\" \"\${_lancedb_libdir}/${LANCEDB_SHARED_LIBRARY_NAME}\" SYMBOLIC)
    ")
  endif()
else()
  install(FILES "${STATIC_LIB_PATH}"
    DESTINATION "${CMAKE_INSTALL_LIBDIR}"
    RENAME "${LANCEDB_STATIC_LIBRARY_NAME}")
endif()
install(FILES "${LANCEDB_GENERATED_HEADER}" DESTINATION "${CMAKE_INSTALL_INCLUDEDIR}")
install(FILES "${CMAKE_BINARY_DIR}/lancedb.pc"
  DESTINATION "${CMAKE_INSTALL_LIBDIR}/pkgconfig")
install(FILES
  "${CMAKE_BINARY_DIR}/lancedbConfig.cmake"
  "${CMAKE_BINARY_DIR}/lancedbConfigVersion.cmake"
  DESTINATION "${LANCEDB_CONFIG_INSTALL_CMAKEDIR}")

# Build and run small installed-package consumers from the current build.
# The script installs into a temporary prefix and uses the same C and C++
# sources as the packaged consumers.
add_custom_target(check-install
  COMMAND ${PYTHON3_EXECUTABLE}
    "${CMAKE_CURRENT_SOURCE_DIR}/.github/scripts/test_install.py"
    --build-dir "${CMAKE_BINARY_DIR}"
    --source-dir "${CMAKE_CURRENT_SOURCE_DIR}"
    --config "$<CONFIG>"
    --export-target "${LANCEDB_EXPORT_VERIFY_TARGET}"
  DEPENDS lancedb
  COMMENT "Checking find_package(lancedb) with installed C and C++ consumers..."
  VERBATIM
)

message(STATUS "=== LanceDB C/C++ Bindings Configuration ===")
message(STATUS "Version: ${LANCEDB_VERSION}")
message(STATUS "Build type: ${CMAKE_BUILD_TYPE}")
if(BUILD_SHARED_LIBS)
  message(STATUS "Library type: Shared")
else()
  message(STATUS "Library type: Static")
endif()
message(STATUS "Rust target triple: ${RUST_TARGET_TRIPLE}")
message(STATUS "lancedb-c library paths: ${LANCEDB_LIB_PATHS}")
if (BUILD_EXAMPLES OR BUILD_TESTS)
  message(STATUS "Arrow library: ${ARROW_LIBRARIES}")
endif()
if(BUILD_EXAMPLES)
  message(STATUS "Examples: Enabled")
else()
  message(STATUS "Examples: Disabled (use -DBUILD_EXAMPLES=ON to enable)")
endif()
if(BUILD_TESTS)
  message(STATUS "Tests: Enabled")
else()
  message(STATUS "Tests: Disabled (use -DBUILD_TESTS=ON to enable)")
endif()
if(BUILD_CONSUMER_TEST)
  message(STATUS "Consumer test: Enabled")
else()
  message(STATUS "Consumer test: Disabled (use -DBUILD_CONSUMER_TEST=ON to enable)")
endif()
if(BUILD_DOCS)
  message(STATUS "Documentation: Enabled")
  message(STATUS "  - HTML output: ${SPHINX_BUILD}/index.html")
else()
  message(STATUS "Documentation: Disabled (use -DBUILD_DOCS=ON to enable)")
endif()
message(STATUS "============================================")

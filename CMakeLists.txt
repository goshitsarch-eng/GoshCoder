# GoshCI's native CLI adapter invokes CMake and CTest on the build host.
# Keep compilation, type checks and behavior tests in the Foundation Makefile.
cmake_minimum_required(VERSION 3.22)
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS
  VERSION foundation.package foundation.lock)
file(STRINGS VERSION version LIMIT_COUNT 1)
project(GoshCoder VERSION "${version}" LANGUAGES NONE)
string(REPLACE "." "[.]" version_pattern "${version}")
set(version_output "^GoshCoder ${version_pattern}[\r\n]*$")
file(STRINGS foundation.package declared REGEX "^version ")
if(NOT declared STREQUAL "version ${PROJECT_VERSION}")
  message(FATAL_ERROR "VERSION and foundation.package disagree")
endif()
if(CMAKE_SOURCE_DIR STREQUAL CMAKE_BINARY_DIR OR CMAKE_CROSSCOMPILING)
  message(FATAL_ERROR "Configure a separate native build directory")
endif()
if(NOT CMAKE_HOST_SYSTEM_PROCESSOR MATCHES "^(arm64|aarch64|x86_64|AMD64)$")
  message(FATAL_ERROR "A native ARM64 or x86-64 host is required")
endif()
if(WIN32 AND CMAKE_HOST_SYSTEM_PROCESSOR MATCHES "^(AMD64|x86_64)$")
  find_package(Python3 3.10 REQUIRED COMPONENTS Interpreter)
  set(app "${CMAKE_CURRENT_BINARY_DIR}/windows/goshcoder.exe")
  add_custom_target(foundation_cli ALL
    COMMAND "${Python3_EXECUTABLE}" tools/windows_build.py --package --out "${CMAKE_CURRENT_BINARY_DIR}"
    COMMAND "${CMAKE_COMMAND}" -E copy_if_different "${app}" "${CMAKE_CURRENT_BINARY_DIR}/goshcoder.exe"
    WORKING_DIRECTORY "${CMAKE_CURRENT_SOURCE_DIR}"
    BYPRODUCTS "${app}" "${CMAKE_CURRENT_BINARY_DIR}/goshcoder.exe"
    VERBATIM)
  enable_testing()
  add_test(NAME foundation_version COMMAND "${app}" --version)
  set_tests_properties(foundation_version PROPERTIES PASS_REGULAR_EXPRESSION "${version_output}")
  set(archive "${CMAKE_CURRENT_BINARY_DIR}/packages/goshcoder-${version}-windows-amd64.zip")
  add_test(NAME foundation_windows
    COMMAND "${Python3_EXECUTABLE}" "${CMAKE_CURRENT_SOURCE_DIR}/tests/windows.py"
            --app "${app}" --archive "${archive}")
  add_test(NAME foundation_identity COMMAND "${CMAKE_COMMAND}" -E compare_files
           "${app}" "${CMAKE_CURRENT_BINARY_DIR}/goshcoder.exe")
  return()
endif()
if(APPLE)
  set(platform macos)
elseif(CMAKE_HOST_SYSTEM_NAME STREQUAL "Linux")
  set(platform linux)
else()
  message(FATAL_ERROR "Unsupported build host")
endif()
find_program(make_cli NAMES gmake make REQUIRED)
find_program(foundation_compiler NAMES foundationc REQUIRED)
execute_process(COMMAND "${foundation_compiler}" --version
                OUTPUT_VARIABLE sdk OUTPUT_STRIP_TRAILING_WHITESPACE
                COMMAND_ERROR_IS_FATAL ANY)
file(STRINGS foundation.package pinned REGEX "^sdk ")
string(REPLACE "sdk " "foundationc " expected "${pinned}")
if(NOT sdk STREQUAL expected)
  message(FATAL_ERROR "The required compiler is ${expected}")
endif()

# Use a clean worker build directory. Keep the installed SDK and source tree unchanged.
# Recreate only our private generated inputs on each build. A directory
# overlay alone keeps deleted or renamed sources in incremental builds.
set(stage "${CMAKE_CURRENT_BINARY_DIR}/CMakeFiles/goshcoder-stage")
set(worker_lock "${CMAKE_CURRENT_BINARY_DIR}/CMakeFiles/goshcoder.lock")
file(READ foundation.lock lock)
string(REPLACE "target linux" "target ${platform}" lock "${lock}")
file(WRITE "${worker_lock}" "${lock}")
add_custom_target(foundation_cli ALL
  COMMAND "${CMAKE_COMMAND}" -E rm -rf "${stage}"
  COMMAND "${CMAKE_COMMAND}" -E make_directory "${stage}"
  COMMAND "${CMAKE_COMMAND}" -E copy "${worker_lock}" "${stage}/foundation.lock"
  COMMAND "${CMAKE_COMMAND}" -E copy_if_different
          VERSION Makefile foundation.package native.c LICENSE NOTICE FOUNDATION-LICENSE
          INSTALL.md SECURITY-REVIEW.md CONFIGURATION.md PROVIDERS.md
          README.md ARCHITECTURE.md CONTRIBUTING.md CHANGELOG.md SECURITY.md VERIFICATION.md "${stage}"
  COMMAND "${CMAKE_COMMAND}" -E copy_directory docs "${stage}/docs"
  COMMAND "${CMAKE_COMMAND}" -E copy_directory data "${stage}/data"
  COMMAND "${CMAKE_COMMAND}" -E copy_directory src "${stage}/src"
  COMMAND "${CMAKE_COMMAND}" -E copy_directory unit "${stage}/unit"
  COMMAND "${CMAKE_COMMAND}" -E copy_directory tests "${stage}/tests"
  COMMAND "${CMAKE_COMMAND}" -E copy_directory tools "${stage}/tools"
  COMMAND "${make_cli}" -C "${stage}" build
  COMMAND "${CMAKE_COMMAND}" -E copy "${stage}/goshcoder" "${CMAKE_CURRENT_BINARY_DIR}/goshcoder"
  WORKING_DIRECTORY "${CMAKE_CURRENT_SOURCE_DIR}"
  BYPRODUCTS "${CMAKE_CURRENT_BINARY_DIR}/goshcoder"
  VERBATIM)
enable_testing()
add_test(NAME foundation_version COMMAND "${CMAKE_CURRENT_BINARY_DIR}/goshcoder" --version)
set_tests_properties(foundation_version PROPERTIES PASS_REGULAR_EXPRESSION "${version_output}")
add_test(NAME foundation_suite COMMAND "${make_cli}" -C "${stage}" test)
add_test(NAME foundation_package COMMAND python3 tests/package.py WORKING_DIRECTORY "${stage}")
add_test(NAME foundation_identity COMMAND "${CMAKE_COMMAND}" -E compare_files
         "${stage}/goshcoder" "${CMAKE_CURRENT_BINARY_DIR}/goshcoder")
set_tests_properties(foundation_package foundation_identity PROPERTIES DEPENDS foundation_suite)

# DEPRECATED: the original engine (psitri::database). It is kept building
# because psitrimdbx, its own tests and some benchmarks still link it, but it
# is no longer part of the cross-engine conformance suite and gets no new
# concept features (gofractally/psitri#2). New code uses the Large Engine
# (sal_art_ref, psitri::big_engine) or the Small Engine (start_ref).
add_library( psitri
             src/database.cpp
             src/node/leaf.cpp
             src/node/inner.cpp
             src/dwal/wal_writer.cpp
             src/dwal/wal_status.cpp
             src/dwal/wal_reader.cpp
             src/dwal/dwal_transaction.cpp
             src/dwal/dwal_database.cpp
             src/dwal/transaction.cpp
             src/dwal/dwal_read_session.cpp
             src/dwal/merge_cursor.cpp
             src/dwal/merge_pool.cpp
         )

target_include_directories( psitri
    PUBLIC 
        $<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}/include>
        $<INSTALL_INTERFACE:include>
        )

# Define XXH_INLINE_ALL to use xxhash as header-only
target_compile_definitions(psitri PUBLIC XXH_INLINE_ALL)

target_link_libraries( psitri PUBLIC sal ucc art psitri_api_transactions)

# The deprecated engine's own suite (about six minutes) is not part of the
# default test run. -DPSITRI_BUILD_TESTS=ON builds and registers it.
option(PSITRI_BUILD_TESTS "Build the deprecated original engine's test suite" OFF)
if(PSITRI_BUILD_TESTS)
    enable_testing()
    find_package(Catch2 3 QUIET)
    if(Catch2_FOUND)
        add_executable(psitri-tests
            tests/test_main.cpp
            tests/leaf_node_test.cpp
            tests/leaf_node_transform_tests.cpp
            tests/inner_node_tests.cpp
            tests/inner_node_util_tests.cpp
            tests/leaf_node_split_test.cpp
            tests/trie_tests.cpp
            tests/tree_context_tests.cpp
            tests/database_test.cpp
            tests/public_api_tests.cpp
            tests/count_keys_tests.cpp
            tests/range_remove_tests.cpp
            tests/subtree_tests.cpp
            tests/tree_handle_tests.cpp
            tests/multi_writer_tests.cpp
            tests/recovery_tests.cpp
            tests/fuzz_tests.cpp
            tests/cursor_tests.cpp
            tests/integrity_tests.cpp
            tests/freed_space_tests.cpp
            tests/edge_case_tests.cpp
            tests/update_value_tests.cpp
            tests/zip_tests.cpp
            tests/deep_recovery_tests.cpp
            tests/coverage_gap_tests.cpp
            tests/tree_ops_tests.cpp
            tests/truncate_tests.cpp
            tests/smart_ptr_tests.cpp
            tests/dwal_tests.cpp
            tests/dwal_snapshot_tests.cpp
            tests/write_buffer_tests.cpp
            tests/value_node_tests.cpp
            tests/live_range_map_tests.cpp
            # MVCC removed (single version 0 everywhere): disabled, not deleted.
            # tests/mvcc_tests.cpp
            # tests/per_txn_version_tests.cpp
            tests/test_dwal_cursor_visibility.cpp
        )
        target_link_libraries(psitri-tests PRIVATE psitri Catch2::Catch2)
        target_compile_definitions(psitri-tests PUBLIC XXH_INLINE_ALL)
        set_target_properties(psitri-tests PROPERTIES
            RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
        add_test(NAME psitri-tests COMMAND psitri-tests)
    endif()
endif()

# A project that includes these headers in a release build with
# -Werror=unused-parameter has to compile (psitri#51; libraries/sal/CMakeLists.txt
# has the reasons and the same target for the sal headers). So every header under
# include/psitri is compiled here with NDEBUG and that error, whatever the build
# type; a header added later is picked up by itself. Built with the test suites
# and not with PSITRI_BUILD_TESTS: the headers are included by projects that
# build none of this engine's own tests.
#
# psitri/node_ptr.hpp is left out by name: it includes sal/shared_ptr.hpp, which
# does not exist, and nothing includes it.
if(BUILD_TESTS)
    file(GLOB_RECURSE PSITRI_PUBLIC_HEADERS CONFIGURE_DEPENDS
        RELATIVE "${CMAKE_CURRENT_SOURCE_DIR}/include"
        "${CMAKE_CURRENT_SOURCE_DIR}/include/psitri/*.hpp"
    )
    list(REMOVE_ITEM PSITRI_PUBLIC_HEADERS "psitri/node_ptr.hpp")
    set(PSITRI_HEADERS_CHECK "${CMAKE_CURRENT_BINARY_DIR}/headers_release_check.cpp")
    set(PSITRI_HEADERS_CHECK_TEXT "// Written by libraries/psitri/CMakeLists.txt.\n")
    foreach(PSITRI_HEADER IN LISTS PSITRI_PUBLIC_HEADERS)
        string(APPEND PSITRI_HEADERS_CHECK_TEXT "#include <${PSITRI_HEADER}>\n")
    endforeach()
    # Through a copy, so that the file changes only when the list does.
    file(WRITE "${PSITRI_HEADERS_CHECK}.in" "${PSITRI_HEADERS_CHECK_TEXT}")
    configure_file("${PSITRI_HEADERS_CHECK}.in" "${PSITRI_HEADERS_CHECK}" COPYONLY)

    add_library(psitri-headers-release-check OBJECT "${PSITRI_HEADERS_CHECK}")
    target_link_libraries(psitri-headers-release-check PRIVATE psitri)
    target_compile_definitions(psitri-headers-release-check PRIVATE NDEBUG)
    target_compile_options(psitri-headers-release-check
        PRIVATE
            -Wall
            -Wextra
            -Werror=unused-parameter
            $<$<CXX_COMPILER_ID:Clang,AppleClang>:-Wno-vla-cxx-extension>
    )
endif()

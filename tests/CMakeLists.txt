# tests/ — the behavioral battery, written against adb, instantiated on every
# engine's NATIVE database type. Test-shims (3rd-party DB wrappers for these
# drivers) will also live here — they are not products.
find_package(Catch2 3 QUIET)

add_executable(kv-compat-test kv_compat_test.cpp)
target_link_libraries(kv-compat-test PRIVATE adb sal_art_ref start_ref start_ver gcart)
target_include_directories(kv-compat-test PRIVATE
    ${PSITRI_SOURCE_DIR}/libraries/sal_art_ref/test)  # heart_kv.hpp (hoist later)
target_compile_definitions(kv-compat-test PRIVATE XXH_INLINE_ALL)
set_target_properties(kv-compat-test PROPERTIES
    RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
add_test(NAME kv-compat-test COMMAND kv-compat-test)

if(Catch2_FOUND)
    add_executable(api-conformance-tests api/conformance.cpp api/large_values.cpp api/small_large_values.cpp api/writers.cpp api/transactions.cpp)
    target_link_libraries(api-conformance-tests PRIVATE psitri::api psitri::transactions psitri::experimental Catch2::Catch2WithMain)
    set_target_properties(api-conformance-tests PROPERTIES RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
    add_test(NAME api-conformance-tests COMMAND api-conformance-tests)

    # A second root written key by key by its own thread (gofractally/psibase#2268).
    add_executable(root-writer-stress-tests api/root_writer_stress.cpp)
    target_link_libraries(root-writer-stress-tests PRIVATE psitri::api Catch2::Catch2WithMain)
    set_target_properties(root-writer-stress-tests PROPERTIES RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
    add_test(NAME root-writer-stress-tests COMMAND root-writer-stress-tests)

    # Blocks built on detached trees with a frame per transaction, appended to a
    # fork database by the session that built them.
    add_executable(detached-blocks-tests api/detached_blocks.cpp)
    target_link_libraries(detached-blocks-tests PRIVATE psitri::api Catch2::Catch2WithMain)
    set_target_properties(detached-blocks-tests PROPERTIES RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
    add_test(NAME detached-blocks-tests COMMAND detached-blocks-tests)

    # Small Engine operating limits: process kill, space reuse, storage ceiling.
    add_executable(small-engine-tests api/small_engine.cpp)
    target_link_libraries(small-engine-tests PRIVATE psitri::api psitri::small Catch2::Catch2WithMain)
    set_target_properties(small-engine-tests PROPERTIES RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
    add_test(NAME small-engine-tests COMMAND small-engine-tests)

    # Small Engine under the process-death model: the engine's crash markers
    # (START_REF_CRASH_POINT) exist only in this target's translation unit.
    add_executable(small-engine-crash-tests api/small_engine_crash.cpp)
    target_compile_definitions(small-engine-crash-tests PRIVATE START_REF_CRASH_POINTS)
    target_link_libraries(small-engine-crash-tests PRIVATE psitri::api psitri::small Catch2::Catch2WithMain ${CMAKE_DL_LIBS})
    set_target_properties(small-engine-crash-tests PROPERTIES RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
    add_test(NAME small-engine-crash-tests COMMAND small-engine-crash-tests)
    set_tests_properties(small-engine-crash-tests PROPERTIES TIMEOUT 900)

    # Large Engine: death of the process at chosen points (gofractally/psitri#44).
    # The crash points are compiled in only here: this binary builds the allocator's
    # sources itself with SAL_CRASH_POINTS, and does not link the sal library, so that
    # every translation unit in it agrees about the markers.
    get_target_property(_lge_sal_sources sal SOURCES)
    get_target_property(_lge_sal_dir sal SOURCE_DIR)
    set(_lge_sources api/large_engine_crash.cpp)
    foreach(_src ${_lge_sal_sources})
        list(APPEND _lge_sources "${_lge_sal_dir}/${_src}")
    endforeach()
    # Every marker name in the sources, for "which points did a campaign never die at".
    # A marker anywhere under libraries/ outside the two libraries this binary compiles
    # with SAL_CRASH_POINTS, or one whose name the pattern below does not capture, would
    # never be targeted: both stop the configuration.
    file(GLOB_RECURSE _lge_marked CONFIGURE_DEPENDS
        "${PSITRI_SOURCE_DIR}/libraries/*.hpp" "${PSITRI_SOURCE_DIR}/libraries/*.cpp")
    set(_lge_points "")
    foreach(_file ${_lge_marked})
        if(_file MATCHES "/sal/crash_point\\.hpp$")
            continue()
        endif()
        file(READ "${_file}" _text)
        string(REGEX MATCHALL "SAL_CRASH_POINT *\\(" _uses "${_text}")
        string(REGEX MATCHALL "SAL_CRASH_POINT\\(\"[a-z0-9_]+:[a-z0-9_]+\"\\)" _found "${_text}")
        list(LENGTH _uses _n_uses)
        list(LENGTH _found _n_found)
        if(NOT _n_uses EQUAL _n_found)
            message(FATAL_ERROR "${_file}: ${_n_uses} SAL_CRASH_POINT uses, ${_n_found} with a name of the form \"area:step\" (a-z, 0-9, _)")
        endif()
        if(_n_uses GREATER 0 AND NOT _file MATCHES "/libraries/(sal|sal_art_ref)/")
            message(FATAL_ERROR "${_file}: crash points outside libraries/sal and libraries/sal_art_ref are not compiled into large-engine-crash-tests")
        endif()
        if(_n_uses GREATER 0)
            set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${_file}")
        endif()
        foreach(_match ${_found})
            string(REGEX REPLACE "SAL_CRASH_POINT\\(\"([a-z0-9_:]+)\"\\)" "\\1" _name "${_match}")
            list(APPEND _lge_points "${_name}")
        endforeach()
    endforeach()
    list(REMOVE_DUPLICATES _lge_points)
    list(SORT _lge_points)
    set(_lge_inc "")
    foreach(_name ${_lge_points})
        string(APPEND _lge_inc "\"${_name}\",\n")
    endforeach()
    file(GENERATE OUTPUT "${CMAKE_CURRENT_BINARY_DIR}/lge_crash/large_engine_crash_points.inc"
         CONTENT "${_lge_inc}")
    add_executable(large-engine-crash-tests ${_lge_sources})
    target_compile_definitions(large-engine-crash-tests PRIVATE SAL_CRASH_POINTS XXH_INLINE_ALL)
    target_include_directories(large-engine-crash-tests PRIVATE
        "${CMAKE_CURRENT_BINARY_DIR}/lge_crash"
        "${PSITRI_SOURCE_DIR}/libraries/sal/include"
        "${PSITRI_SOURCE_DIR}/libraries/sal_art_ref/include"
        "${PSITRI_SOURCE_DIR}/libraries/psitri_api/include")
    target_link_libraries(large-engine-crash-tests PRIVATE adb ucc Catch2::Catch2WithMain)
    target_compile_features(large-engine-crash-tests PRIVATE cxx_std_23)
    set_target_properties(large-engine-crash-tests PROPERTIES RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
    # A store written by main at 9337d4c, the last commit before the mapped `header` file
    # carried a layout stamp: the [format] tests open one and must be refused. The helper
    # is built from that commit's own sources, taken out of this repository's history;
    # where the history is not there (a source archive, a shallow clone) the case that
    # needs it is left out and the synthetic one still runs.
    set(_lge_old_commit 9337d4c)
    set(_lge_old_dir "${CMAKE_CURRENT_BINARY_DIR}/store_format_${_lge_old_commit}")
    find_package(Git QUIET)
    set(_lge_old_ok FALSE)
    if(GIT_FOUND)
        execute_process(COMMAND "${GIT_EXECUTABLE}" -C "${PSITRI_SOURCE_DIR}" cat-file -e "${_lge_old_commit}^{commit}"
            RESULT_VARIABLE _lge_old_missing OUTPUT_QUIET ERROR_QUIET)
        if(_lge_old_missing EQUAL 0)
            if(NOT EXISTS "${_lge_old_dir}/libraries/sal/src/allocator.cpp")
                file(MAKE_DIRECTORY "${_lge_old_dir}")
                execute_process(
                    COMMAND "${GIT_EXECUTABLE}" -C "${PSITRI_SOURCE_DIR}" archive
                            -o "${_lge_old_dir}/sources.tar" "${_lge_old_commit}"
                            libraries/sal libraries/sal_art_ref libraries/adb libraries/psitri_api
                    RESULT_VARIABLE _lge_old_failed OUTPUT_QUIET ERROR_QUIET)
                if(_lge_old_failed EQUAL 0)
                    execute_process(
                        COMMAND "${CMAKE_COMMAND}" -E tar xf "${_lge_old_dir}/sources.tar"
                        WORKING_DIRECTORY "${_lge_old_dir}"
                        OUTPUT_QUIET ERROR_QUIET)
                endif()
            endif()
            if(EXISTS "${_lge_old_dir}/libraries/sal/src/allocator.cpp")
                set(_lge_old_ok TRUE)
            endif()
        endif()
    endif()
    if(_lge_old_ok)
        set(_lge_old_sources api/old_store_writer.cpp)
        foreach(_src ${_lge_sal_sources})
            list(APPEND _lge_old_sources "${_lge_old_dir}/libraries/sal/${_src}")
        endforeach()
        add_executable(old-store-writer ${_lge_old_sources})
        target_compile_definitions(old-store-writer PRIVATE XXH_INLINE_ALL)
        target_include_directories(old-store-writer PRIVATE
            "${_lge_old_dir}/libraries/sal/include"
            "${_lge_old_dir}/libraries/sal_art_ref/include"
            "${_lge_old_dir}/libraries/psitri_api/include"
            "${_lge_old_dir}/libraries/adb/include")
        target_link_libraries(old-store-writer PRIVATE ucc)
        target_compile_features(old-store-writer PRIVATE cxx_std_23)
        set_target_properties(old-store-writer PROPERTIES RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
        add_dependencies(large-engine-crash-tests old-store-writer)
        target_compile_definitions(large-engine-crash-tests PRIVATE
            LGE_OLD_STORE_WRITER="$<TARGET_FILE:old-store-writer>")
    else()
        message(STATUS "large-engine-crash-tests: commit ${_lge_old_commit} is not in this checkout; the test of a store written by it is left out")
    endif()
    add_test(NAME large-engine-crash-tests COMMAND large-engine-crash-tests)
    # Above what its cases allow their children between them: the two [fault] sweeps may
    # run 600 s each (fault_child_seconds in large_engine_crash.cpp), everything else
    # takes a few minutes. A case that hangs is ended by its own limit, with a message,
    # before this one ends the whole binary without one.
    set_tests_properties(large-engine-crash-tests PROPERTIES TIMEOUT 1800)

    # The same writer and reader cases on the engines layered over others.
    if(TARGET psitri)
        add_executable(layered-conformance-tests api/layered.cpp)
        target_link_libraries(layered-conformance-tests PRIVATE psitri psitri::api psitri::experimental Catch2::Catch2WithMain)
        set_target_properties(layered-conformance-tests PROPERTIES RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
        add_test(NAME layered-conformance-tests COMMAND layered-conformance-tests)
    endif()
endif()

if(UNIX AND NOT CMAKE_CROSSCOMPILING)
    add_subdirectory(durability)
endif()

# psitri-walk: a deterministic fingerprint of a Large Engine store's logical content.
add_executable(psitri-walk psitri_walk.cpp)
target_link_libraries(psitri-walk PRIVATE psitri::big)
set_target_properties(psitri-walk PROPERTIES RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin")
if(BUILD_TESTS)
    add_test(NAME psitri-walk-self-test COMMAND psitri-walk --self-test)
endif()

#include <psitri_test/scratch.hpp>
#include <catch2/catch_test_macros.hpp>
#include <sal/debug.hpp>
#include <sal/mapping.hpp>

#include <cerrno>
#include <filesystem>
#include <memory>
#include <fstream>
#include <string>
#include <vector>

namespace fs = std::filesystem;

// Size constants
constexpr size_t MB          = 1024 * 1024;
constexpr size_t LARGE_SIZE  = 16 * MB;  // 16 MB
constexpr size_t MEDIUM_SIZE = 4 * MB;   // 4 MB for initial content

TEST_CASE("Memory mapping basic operations", "[mapping]")
{
   // Create a temporary file path
   fs::path temp_path = psitri_test::scratch() / "sal_test_mapping.dat";

   // Make sure we start clean
   fs::remove(temp_path);

   SECTION("Empty file mapping")
   {
      // Create an empty file
      std::ofstream file(temp_path);
      file.close();

      // Map the empty file
      sal::mapping map(temp_path, sal::access_mode::read_write);

      // Check initial state
      REQUIRE(map.size() == 0);
      REQUIRE(map.data() == nullptr);

      // Resize the mapping to 16 MB
      auto old_data = map.resize(LARGE_SIZE);

      // Old data should be null since file was empty
      REQUIRE(old_data == nullptr);

      // New size and data should be valid
      REQUIRE(map.size() == LARGE_SIZE);
      REQUIRE(map.data() != nullptr);

      // Check we can write to it (just first 1 MB to save memory)
      auto data_ptr = static_cast<char*>(map.data());
      std::memset(data_ptr, 0xFF, MB);

      // Verify data
      for (size_t i = 0; i < 1024; i++)
      {
         REQUIRE(data_ptr[i] == static_cast<char>(0xFF));
      }
   }

   SECTION("Non-empty file mapping and resize")
   {
      // Create a file with some content (4 MB)
      std::vector<char> init_data(MEDIUM_SIZE, 0xAA);

      {
         std::ofstream file(temp_path, std::ios::binary);
         file.write(init_data.data(), init_data.size());
      }

      // Map the file
      sal::mapping map(temp_path, sal::access_mode::read_write);

      // Check initial state
      REQUIRE(map.size() == MEDIUM_SIZE);
      REQUIRE(map.data() != nullptr);

      // Check content is what we wrote (sampling a few points)
      auto data_ptr = static_cast<const char*>(map.data());
      for (size_t i = 0; i < 1024; i++)
      {
         REQUIRE(data_ptr[i] == static_cast<char>(0xAA));
      }
      REQUIRE(data_ptr[MEDIUM_SIZE - 1] == static_cast<char>(0xAA));

      // Resize the mapping to 16 MB
      auto old_data = map.resize(LARGE_SIZE);

      // Old data should not be null
      REQUIRE(old_data != nullptr);

      // New size and data should be valid
      REQUIRE(map.size() == LARGE_SIZE);
      REQUIRE(map.data() != nullptr);

      // Verify content is preserved in first part (sampling)
      data_ptr = static_cast<const char*>(map.data());
      for (size_t i = 0; i < 1024; i++)
      {
         REQUIRE(data_ptr[i] == static_cast<char>(0xAA));
      }

      // Check a few points throughout the file
      REQUIRE(data_ptr[MEDIUM_SIZE / 2] == static_cast<char>(0xAA));
      REQUIRE(data_ptr[MEDIUM_SIZE - 1] == static_cast<char>(0xAA));

      // Write to the newly extended part
      auto write_ptr = static_cast<char*>(map.data()) + MEDIUM_SIZE;
      std::memset(write_ptr, 0xBB, 1024);

      // Verify this section was written correctly
      for (size_t i = 0; i < 1024; i++)
      {
         REQUIRE(write_ptr[i] == static_cast<char>(0xBB));
      }
   }

   // Clean up
   fs::remove(temp_path);
}
#include <sys/wait.h>
#include <unistd.h>

namespace
{
   // A child process that only waits: from its fork on it has a copy of every
   // descriptor this process had open, as any child has between its fork and its
   // exec. It ends when this value is destroyed.
   struct child_with_our_descriptors
   {
      int   go[2] = {-1, -1};
      pid_t pid   = -1;
      child_with_our_descriptors()
      {
         REQUIRE(::pipe(go) == 0);
         pid = ::fork();
         if (pid == 0)
         {  // (nothing of the test framework runs in the child)
            ::close(go[1]);
            char    byte;
            ssize_t n;
            while ((n = ::read(go[0], &byte, 1)) < 0 && errno == EINTR)
            {
            }  // until the parent closes its end
            ::_exit(0);
         }
         ::close(go[0]);
         REQUIRE(pid > 0);
      }
      ~child_with_our_descriptors()
      {
         ::close(go[1]);
         int status = 0;
         ::waitpid(pid, &status, 0);
      }
   };
}  // namespace

// A flock belongs to the open file, not to the descriptor: closing the descriptor
// releases it only when no copy is left, and a child process has a copy of every
// descriptor from its fork until its exec. A mapping that is given up while a child
// is being started must not leave its file locked until that exec.
TEST_CASE("A mapping given up beside a child process leaves its file unlocked", "[mapping][lock]")
{
   const fs::path path =
       psitri_test::scratch() / ("sal_test_mapping_unlock_" + std::to_string(::getpid()) + ".dat");
   fs::remove(path);
   {
      sal::mapping made(path, sal::access_mode::read_write);
      made.resize(MB);
   }
   for (auto mode : {sal::access_mode::read_write, sal::access_mode::read_only})
   {
      INFO("held " << (mode == sal::access_mode::read_write ? "exclusively" : "shared"));
      auto held = std::make_unique<sal::mapping>(path, mode);
      child_with_our_descriptors child;
      held.reset();  // unmapped, unlocked, closed
      // exclusively: what the next writer asks for
      REQUIRE_NOTHROW(sal::mapping(path, sal::access_mode::read_write));
   }
   fs::remove(path);
}

#pragma once
// Where a test puts the databases and files it makes, and who removes them.
//
// A test must remove what it created, by itself, by the path it made, whether
// it passes or fails (gofractally/psitri#70). Two tools, both header-only:
//
//   psitri_test::scratch_dir d("name");   // a guard: a new, empty, uniquely
//   use(d.path());                        // named directory, removed with all
//                                         // its content when d goes out of scope
//
//   auto dir = psitri_test::scratch() / "name";
//                                         // in place of
//                                         // std::filesystem::temp_directory_path() / "name":
//                                         // scratch() is ONE directory made for
//                                         // this test program (this process),
//                                         // removed with all its content when
//                                         // the program ends
//
// scratch() also keeps two test programs that use the same fixed name apart
// (ctest -j runs them side by side), which temp_directory_path() did not.
//
// Both make their directory under std::filesystem::temp_directory_path(),
// that is under $TMPDIR. tests/run-suite.sh points TMPDIR at one folder for
// the whole run, checks that the run left nothing in it, and removes it:
// that is what catches a test program that was killed before it could
// remove anything.
//
// To keep the files (to look at a failure): PSITRI_TEST_KEEP=1. Nothing is
// then removed, and each kept directory is named on stderr. Off by default.
//
// A child made by fork() shares the directories of its parent and never
// removes them: only the process that made a directory removes it.

#include <cstdio>
#include <cstdlib>
#include <filesystem>
#include <stdexcept>
#include <string>
#include <string_view>
#include <system_error>

#include <unistd.h>

namespace psitri_test
{
   /// PSITRI_TEST_KEEP=1: tests keep what they made (off by default).
   inline bool keep_files()
   {
      const char* v = std::getenv("PSITRI_TEST_KEEP");
      return v && *v && std::string_view(v) != "0";
   }

   namespace detail
   {
      inline std::filesystem::path make_unique_directory(std::string_view name)
      {
         std::string pattern =
             (std::filesystem::temp_directory_path() / (std::string(name) + "-XXXXXX")).string();
         if (!::mkdtemp(pattern.data()))
            throw std::runtime_error("psitri_test: cannot make a directory like " + pattern);
         return pattern;
      }

      inline void remove_or_keep(const std::filesystem::path& path, pid_t maker) noexcept
      {
         if (path.empty() || ::getpid() != maker)
            return;
         if (keep_files())
         {
            std::fprintf(stderr, "PSITRI_TEST_KEEP: kept %s\n", path.c_str());
            return;
         }
         std::error_code ignored;
         std::filesystem::remove_all(path, ignored);
      }
   }  // namespace detail

   /// A new, empty directory of its own, removed when the guard ends.
   class scratch_dir
   {
     public:
      explicit scratch_dir(std::string_view name = "psitri-test")
          : _path(detail::make_unique_directory(name)), _maker(::getpid())
      {
      }
      ~scratch_dir() { detail::remove_or_keep(_path, _maker); }
      scratch_dir(const scratch_dir&)            = delete;
      scratch_dir& operator=(const scratch_dir&) = delete;

      const std::filesystem::path& path() const noexcept { return _path; }
      operator const std::filesystem::path&() const noexcept { return _path; }
      std::filesystem::path operator/(const std::filesystem::path& below) const
      {
         return _path / below;
      }

     private:
      std::filesystem::path _path;
      pid_t                 _maker;
   };

   /// The one directory of this test program, made at the first call and
   /// removed, with everything under it, when the program ends.
   inline const std::filesystem::path& scratch()
   {
      static scratch_dir program("psitri-test-" + std::to_string(::getpid()));
      return program.path();
   }
}  // namespace psitri_test

#pragma once
// ─────────────────────────────────────────────────────────────────
// StreaMonitor C++ — In-place self update
//
// Deployment is a file copy: put the new build next to the running one as
//   StreaMonitor.exe.new      (and optionally StripHelper.exe.new)
// The app notices, shows "Update ready", and on request swaps the files and
// restarts itself through a tiny detached script, so nobody has to touch the
// machine. Also reachable over the web API (/api/update).
// ─────────────────────────────────────────────────────────────────

#include <filesystem>
#include <functional>
#include <string>

namespace sm::updater
{
    struct Pending
    {
        bool available = false;
        std::filesystem::path newExe;   // StreaMonitor.exe.new
        std::uintmax_t bytes = 0;
        std::string modified;           // ISO-ish local time of the .new file
        bool stripHelper = false;       // StripHelper.exe.new is waiting too
    };

    // Path of the running executable.
    std::filesystem::path exePath();
    // Build stamp of the running executable (compile date and time).
    std::string buildStamp();
    // Is a new build waiting next to the executable?
    Pending check();
    // Launch the swap script and ask the app to shut down. `requestShutdown`
    // must make the process exit soon (the script waits for the PID to go).
    // Returns false (and leaves everything in place) if nothing is pending or
    // the script could not be started.
    bool applyAndRestart(const std::function<void()> &requestShutdown, std::string &error);
} // namespace sm::updater

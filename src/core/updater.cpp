#include "core/updater.h"
#include <spdlog/spdlog.h>
#include <chrono>
#include <ctime>
#include <fstream>
#include <iomanip>
#include <sstream>

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#else
#include <unistd.h>
#include <cstdlib>
#endif

namespace fs = std::filesystem;

namespace sm::updater
{
    fs::path exePath()
    {
#ifdef _WIN32
        char buf[MAX_PATH];
        DWORD n = GetModuleFileNameA(nullptr, buf, MAX_PATH);
        return n > 0 ? fs::path(std::string(buf, n)) : fs::path();
#else
        std::error_code ec;
        auto p = fs::read_symlink("/proc/self/exe", ec);
        return ec ? fs::path() : p;
#endif
    }

    std::string buildStamp()
    {
        return std::string(__DATE__) + " " + __TIME__;
    }

    Pending check()
    {
        Pending p;
        std::error_code ec;
        fs::path exe = exePath();
        if (exe.empty())
            return p;
        fs::path cand = exe;
        cand += ".new";
        if (!fs::is_regular_file(cand, ec))
            return p;
        p.available = true;
        p.newExe = cand;
        p.bytes = fs::file_size(cand, ec);
        auto t = fs::last_write_time(cand, ec);
        if (!ec)
        {
            auto sys = std::chrono::time_point_cast<std::chrono::seconds>(
                t - fs::file_time_type::clock::now() + std::chrono::system_clock::now());
            std::time_t tt = std::chrono::system_clock::to_time_t(sys);
            std::tm tm{};
#ifdef _WIN32
            localtime_s(&tm, &tt);
#else
            localtime_r(&tt, &tm);
#endif
            std::ostringstream os;
            os << std::put_time(&tm, "%Y-%m-%d %H:%M");
            p.modified = os.str();
        }
        fs::path sh = exe.parent_path() / "StripHelper.exe.new";
        p.stripHelper = fs::is_regular_file(sh, ec);
        return p;
    }

    bool applyAndRestart(const std::function<void()> &requestShutdown, std::string &error)
    {
        Pending p = check();
        if (!p.available)
        {
            error = "No update file next to the executable";
            return false;
        }
        std::error_code ec;
        fs::path exe = exePath();
        if (p.bytes < 1024 * 1024)
        {
            error = "The .new file is too small to be a build";
            return false;
        }
#ifdef _WIN32
        // A detached cmd script: wait for this PID to exit, swap, relaunch, delete itself.
        char tmpDir[MAX_PATH];
        GetTempPathA(MAX_PATH, tmpDir);
        fs::path script = fs::path(tmpDir) / ("sm_update_" + std::to_string(GetCurrentProcessId()) + ".cmd");
        std::string exeS = exe.string(), dir = exe.parent_path().string();
        std::string oldS = exeS + ".old", newS = exeS + ".new";
        std::string shNew = (exe.parent_path() / "StripHelper.exe.new").string();
        std::string shExe = (exe.parent_path() / "StripHelper.exe").string();
        std::string shOld = shExe + ".old";
        {
            std::ofstream f(script, std::ios::binary);
            if (!f)
            {
                error = "Could not write the update script";
                return false;
            }
            // No console is attached to this script (it runs detached), so no
            // `timeout`; `ping` is the headless sleep. The PID is matched as a
            // whole column (" pid ") so the check is independent of the system
            // language. Give up after ~3 min.
            f << "@echo off\r\n"
              << "setlocal EnableDelayedExpansion\r\n"
              << "set PID=" << GetCurrentProcessId() << "\r\n"
              << "set TRIES=0\r\n"
              << ":wait\r\n"
              << "tasklist /FI \"PID eq %PID%\" /NH 2>nul | findstr /C:\" %PID% \" >nul\r\n"
              << "if not errorlevel 1 (\r\n"
              << "  set /a TRIES+=1\r\n"
              << "  if !TRIES! GEQ 180 goto giveup\r\n"
              << "  ping -n 2 127.0.0.1 >nul\r\n"
              << "  goto wait\r\n"
              << ")\r\n"
              << "ping -n 2 127.0.0.1 >nul\r\n"
              << "if exist \"" << oldS << "\" del /f /q \"" << oldS << "\"\r\n"
              << "move /y \"" << exeS << "\" \"" << oldS << "\" >nul\r\n"
              << "move /y \"" << newS << "\" \"" << exeS << "\" >nul\r\n"
              << "if errorlevel 1 (move /y \"" << oldS << "\" \"" << exeS << "\" >nul)\r\n"
              << "if exist \"" << shNew << "\" (\r\n"
              << "  if exist \"" << shOld << "\" del /f /q \"" << shOld << "\"\r\n"
              << "  if exist \"" << shExe << "\" move /y \"" << shExe << "\" \"" << shOld << "\" >nul\r\n"
              << "  move /y \"" << shNew << "\" \"" << shExe << "\" >nul\r\n"
              << ")\r\n"
              << "cd /d \"" << dir << "\"\r\n"
              << "start \"\" /D \"" << dir << "\" \"" << exeS << "\"\r\n"
              << "goto done\r\n"
              << ":giveup\r\n"
              << "echo StreaMonitor did not exit in time; update left in place > \"" << (exe.parent_path() / "update-failed.txt").string() << "\"\r\n"
              << ":done\r\n"
              << "del /f /q \"%~f0\"\r\n";
        }
        std::string cmd = "cmd.exe /c \"\"" + script.string() + "\"\"";
        STARTUPINFOA si{};
        si.cb = sizeof(si);
        PROCESS_INFORMATION pi{};
        std::string cmdLine = cmd;
        // Leave any job object we were started in (a launcher that kills its
        // process tree on exit would otherwise take the swap script with it).
        // CREATE_NO_WINDOW gives cmd a hidden console; DETACHED_PROCESS must not
        // be used: without any console, cmd hangs on the first pipe.
        DWORD flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
        BOOL ok = CreateProcessA(nullptr, cmdLine.data(), nullptr, nullptr, FALSE,
                                 flags | CREATE_BREAKAWAY_FROM_JOB,
                                 nullptr, dir.c_str(), &si, &pi);
        if (!ok)
        {
            cmdLine = cmd;
            ok = CreateProcessA(nullptr, cmdLine.data(), nullptr, nullptr, FALSE,
                                flags, nullptr, dir.c_str(), &si, &pi);
        }
        if (!ok)
        {
            error = "Could not start the update script";
            fs::remove(script, ec);
            return false;
        }
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
        spdlog::info("Update: swap script started, shutting down for restart");
#else
        error = "Self-update is implemented for Windows only";
        return false;
#endif
        requestShutdown();
        return true;
    }
} // namespace sm::updater

// ─────────────────────────────────────────────────────────────────
// StreaMonitor C++ — N_m3u8DL-RE external recorder implementation
// ─────────────────────────────────────────────────────────────────

#include "downloaders/n_m3u8dl_recorder.h"
#include "utils/thumbnail_generator.h"
#include <spdlog/spdlog.h>
#include <filesystem>
#include <string>
#include <array>
#include <cstdio>
#include <cmath>
#include <thread>
#include <chrono>
#include <mutex>
#include <limits>
#include <cerrno>

#ifdef _WIN32
#include <windows.h>
#else
#include <sys/types.h>
#include <sys/wait.h>
#include <signal.h>
#include <unistd.h>
#include <fcntl.h>
#include <poll.h>
#endif

extern "C"
{
#include <libavformat/avformat.h>
}

namespace fs = std::filesystem;

namespace
{
    std::string redactExternalOutput(std::string line)
    {
        // N_m3u8DL-RE may echo the signed input/segment URLs. Keep useful
        // progress text but never persist bearer tokens or proxy credentials.
        size_t pos = 0;
        while ((pos = line.find("http", pos)) != std::string::npos)
        {
            const size_t end = line.find_first_of(" \t\r\n\"'", pos);
            line.replace(pos, (end == std::string::npos ? line.size() : end) - pos,
                         "[URL REDACTED]");
            pos += 14;
        }
        return line;
    }

    double probeStartTime(const fs::path &mediaFile)
    {
        AVFormatContext *ctx = nullptr;
        if (avformat_open_input(&ctx, mediaFile.string().c_str(), nullptr, nullptr) < 0)
            return std::numeric_limits<double>::quiet_NaN();
        if (avformat_find_stream_info(ctx, nullptr) < 0)
        {
            avformat_close_input(&ctx);
            return std::numeric_limits<double>::quiet_NaN();
        }

        double start = std::numeric_limits<double>::quiet_NaN();
        if (ctx->start_time != AV_NOPTS_VALUE)
            start = static_cast<double>(ctx->start_time) / AV_TIME_BASE;
        else
        {
            for (unsigned i = 0; i < ctx->nb_streams; ++i)
            {
                const AVStream *stream = ctx->streams[i];
                if (stream->start_time == AV_NOPTS_VALUE)
                    continue;
                const double candidate = stream->start_time * av_q2d(stream->time_base);
                if (!std::isfinite(start) || candidate < start)
                    start = candidate;
            }
        }
        avformat_close_input(&ctx);
        return start;
    }

#ifdef _WIN32
    std::string quoteWindowsArgument(const std::string &arg)
    {
        if (!arg.empty() && arg.find_first_of(" \t\"") == std::string::npos)
            return arg;

        std::string quoted(1, '"');
        size_t backslashes = 0;
        for (char ch : arg)
        {
            if (ch == '\\')
            {
                ++backslashes;
                continue;
            }
            if (ch == '"')
            {
                quoted.append(backslashes * 2 + 1, '\\');
                quoted += '"';
                backslashes = 0;
                continue;
            }
            quoted.append(backslashes, '\\');
            backslashes = 0;
            quoted += ch;
        }
        quoted.append(backslashes * 2, '\\');
        quoted += '"';
        return quoted;
    }
#endif

    int runExternalCommand(const std::vector<std::string> &args)
    {
        if (args.empty())
            return -1;
#ifdef _WIN32
        std::string commandLine;
        for (const auto &arg : args)
        {
            if (!commandLine.empty())
                commandLine += ' ';
            commandLine += quoteWindowsArgument(arg);
        }

        STARTUPINFOA startup{};
        startup.cb = sizeof(startup);
        PROCESS_INFORMATION process{};
        if (!CreateProcessA(nullptr, commandLine.data(), nullptr, nullptr, FALSE,
                            CREATE_NO_WINDOW, nullptr, nullptr, &startup, &process))
            return -1;
        WaitForSingleObject(process.hProcess, INFINITE);
        DWORD exitCode = 1;
        GetExitCodeProcess(process.hProcess, &exitCode);
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
        return static_cast<int>(exitCode);
#else
        pid_t pid = fork();
        if (pid < 0)
            return -1;
        if (pid == 0)
        {
            std::vector<char *> argv;
            argv.reserve(args.size() + 1);
            for (const auto &arg : args)
                argv.push_back(const_cast<char *>(arg.c_str()));
            argv.push_back(nullptr);
            execvp(argv[0], argv.data());
            _exit(127);
        }
        int status = 0;
        while (waitpid(pid, &status, 0) < 0 && errno == EINTR)
        {
        }
        return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
#endif
    }

    bool promoteVerifiedFile(const fs::path &temporary,
                             const fs::path &destination,
                             const std::shared_ptr<spdlog::logger> &log)
    {
        std::error_code ec;
        fs::path rollback = destination;
        rollback += ".pre-mux";
        for (unsigned suffix = 1; fs::exists(rollback, ec); ++suffix)
        {
            rollback = destination;
            rollback += ".pre-mux." + std::to_string(suffix);
        }

        const bool hadDestination = fs::exists(destination, ec);
        if (hadDestination)
        {
            fs::rename(destination, rollback, ec);
            if (ec)
            {
                log->warn("Could not preserve existing mux output: {}", ec.message());
                return false;
            }
        }

        fs::rename(temporary, destination, ec);
        if (ec)
        {
            const std::string replaceError = ec.message();
            if (hadDestination)
            {
                std::error_code restoreEc;
                fs::rename(rollback, destination, restoreEc);
                if (restoreEc)
                    log->error("Mux replacement failed and rollback remains at {}: {}",
                               rollback.string(), replaceError);
            }
            else
            {
                log->warn("Mux replacement failed: {}", replaceError);
            }
            return false;
        }

        if (hadDestination)
        {
            fs::remove(rollback, ec);
            if (ec)
                log->warn("Verified mux is active but rollback could not be removed: {}",
                          rollback.string());
        }
        return true;
    }
} // anonymous namespace

namespace sm
{

    NM3U8DLRecorder::NM3U8DLRecorder(const AppConfig &config)
        : config_(config)
    {
    }

    void NM3U8DLRecorder::logExternalLine(const std::string &line)
    {
        const std::string safeLine = redactExternalOutput(line);
        // N_m3u8DL-RE format: "HH:MM:SS.mmm LEVEL: message"
        // or "Unhandled exception: ..."
        if (safeLine.find("ERROR") != std::string::npos ||
            safeLine.find("Unhandled exception") != std::string::npos)
        {
            log_->error("[N_m3u8DL] {}", safeLine);
        }
        else if (safeLine.find("WARN ") != std::string::npos)
        {
            log_->warn("[N_m3u8DL] {}", safeLine);
        }
        else
        {
            log_->debug("[N_m3u8DL] {}", safeLine);
        }
    }

    bool NM3U8DLRecorder::isAvailable(const std::string &binaryPath)
    {
        if (binaryPath.empty())
            return false;

        // Check if it's an absolute path that exists
        if (fs::exists(binaryPath))
            return true;

        // Try running it with --version to see if it's on PATH
#ifdef _WIN32
        std::string cmd = "\"" + binaryPath + "\" --version >nul 2>&1";
#else
        std::string cmd = "\"" + binaryPath + "\" --version >/dev/null 2>&1";
#endif
        return std::system(cmd.c_str()) == 0;
    }

    std::vector<std::string> NM3U8DLRecorder::buildArgs(
        const std::string &hlsUrl,
        const std::string &outputDir,
        const std::string &outputName,
        const std::string &userAgent,
        const std::map<std::string, std::string> &headers,
        const std::string &proxyUrl) const
    {
        std::vector<std::string> args;
        args.push_back(config_.n_m3u8dlPath.string());
        args.push_back(hlsUrl);

        args.push_back("--save-dir");
        args.push_back(outputDir);

        args.push_back("--save-name");
        args.push_back(outputName);

        // Tmp dir inside output dir to keep things clean
        args.push_back("--tmp-dir");
        args.push_back((fs::path(outputDir) / ".tmp_nm3u8dl").string());

        // Binary merge with real-time merge preserves broadcast timestamps
        // in separate .mp4 (video) and .m4a (audio) sidecar files. We then
        // post-mux with computed A/V offset trimming for perfect sync.
        args.push_back("--live-real-time-merge");
        args.push_back("--binary-merge");

        // Thread count — use 4 for live to avoid overwhelming CDN
        args.push_back("--thread-count");
        args.push_back("4");

        // Retry
        args.push_back("--download-retry-count");
        args.push_back("5");

        // Auto-select best streams
        args.push_back("--auto-select");

        // Inherit auth/query params from input URL to child playlist/segments.
        // Required for CB split A/V where audio chunklist URLs may omit signed
        // query tokens in relative URIs.
        args.push_back("--append-url-params");

        // Delete temp files when done
        args.push_back("--del-after-done");

        // No update check
        args.push_back("--disable-update-check");

        // No ANSI colors in log output
        args.push_back("--no-ansi-color");

        // Log level — keep INFO so we capture everything, but we filter on our side
        args.push_back("--log-level");
        args.push_back("INFO");

        // No -M: we handle post-recording mux ourselves with A/V offset
        // correction. N_m3u8DL-RE produces raw .mp4 + .m4a sidecars.

        // Chunk-by-duration: let N_m3u8DL-RE stop cleanly at the limit.
        // Each chunk gets independent A/V offset correction during post-mux.
        if (config_.recordingMode == 2 && config_.chunkDurationMin > 0)
        {
            int mins = config_.chunkDurationMin;
            int h = mins / 60;
            int m = mins % 60;
            char buf[16];
            std::snprintf(buf, sizeof(buf), "%02d:%02d:00", h, m);
            args.push_back("--live-record-limit");
            args.push_back(buf);
        }

        // User agent
        if (!userAgent.empty())
        {
            args.push_back("-H");
            args.push_back("User-Agent: " + userAgent);
        }
        else if (!config_.userAgent.empty())
        {
            args.push_back("-H");
            args.push_back("User-Agent: " + config_.userAgent);
        }

        // Custom headers
        for (const auto &[key, val] : headers)
        {
            args.push_back("-H");
            args.push_back(key + ": " + val);
        }

        // Proxy
        if (!proxyUrl.empty())
        {
            args.push_back("--custom-proxy");
            args.push_back(proxyUrl);
        }

        // FFmpeg binary path (for muxing)
        if (!config_.ffmpegPath.empty() && config_.ffmpegPath != "ffmpeg")
        {
            args.push_back("--ffmpeg-binary-path");
            args.push_back(config_.ffmpegPath.string());
        }

        return args;
    }

#ifdef _WIN32
    int NM3U8DLRecorder::runProcess(const std::vector<std::string> &args,
                                    CancellationToken &cancel,
                                    const std::string &pipeEnv)
    {
        static std::mutex environmentMutex;

        // Build command line string
        std::string cmdLine;
        for (const auto &arg : args)
        {
            if (!cmdLine.empty())
                cmdLine += ' ';
            const bool needsQuotes = arg.empty() ||
                                     arg.find_first_of(" \t\"") != std::string::npos;
            if (!needsQuotes)
            {
                cmdLine += arg;
                continue;
            }

            cmdLine += '"';
            size_t backslashes = 0;
            for (char ch : arg)
            {
                if (ch == '\\')
                {
                    ++backslashes;
                    continue;
                }
                if (ch == '"')
                {
                    cmdLine.append(backslashes * 2 + 1, '\\');
                    cmdLine += '"';
                    backslashes = 0;
                    continue;
                }
                cmdLine.append(backslashes, '\\');
                backslashes = 0;
                cmdLine += ch;
            }
            cmdLine.append(backslashes * 2, '\\');
            cmdLine += '"';
        }

        SECURITY_ATTRIBUTES sa{};
        sa.nLength = sizeof(sa);
        sa.bInheritHandle = TRUE;

        HANDLE hReadPipe, hWritePipe;
        CreatePipe(&hReadPipe, &hWritePipe, &sa, 0);
        SetHandleInformation(hReadPipe, HANDLE_FLAG_INHERIT, 0);

        STARTUPINFOA si{};
        si.cb = sizeof(si);
        si.dwFlags = STARTF_USESTDHANDLES;
        si.hStdOutput = hWritePipe;
        si.hStdError = hWritePipe;

        PROCESS_INFORMATION pi{};
        BOOL ok = FALSE;
        {
            // Environment mutation is protected only around process creation;
            // CreateProcess takes its own copy, so concurrent recorders remain safe.
            std::lock_guard environmentLock(environmentMutex);
            std::string previousValue;
            bool hadPreviousValue = false;
            if (!pipeEnv.empty())
            {
                char previous[32768];
                DWORD len = GetEnvironmentVariableA("N_M3U8DL_NO_FFMPEG_PIPE",
                                                    previous, sizeof(previous));
                if (len > 0 && len < sizeof(previous))
                {
                    previousValue.assign(previous, len);
                    hadPreviousValue = true;
                }
                SetEnvironmentVariableA("N_M3U8DL_NO_FFMPEG_PIPE", pipeEnv.c_str());
            }

            ok = CreateProcessA(nullptr, cmdLine.data(), nullptr, nullptr,
                                TRUE, CREATE_NO_WINDOW, nullptr, nullptr, &si, &pi);

            if (!pipeEnv.empty())
                SetEnvironmentVariableA("N_M3U8DL_NO_FFMPEG_PIPE",
                                        hadPreviousValue ? previousValue.c_str() : nullptr);
        }
        CloseHandle(hWritePipe);

        if (!ok)
        {
            CloseHandle(hReadPipe);
            log_->error("Failed to start N_m3u8DL-RE process");
            return -1;
        }

        // Read output in a loop, check for cancellation
        char buf[4096];
        DWORD bytesRead;
        int nonRecordableChecks = 0;
        auto nextStatusCheck = std::chrono::steady_clock::now() + std::chrono::seconds(15);
        auto recordDeadline = std::chrono::steady_clock::time_point::max();
        if (config_.recordingMode == 2 && config_.chunkDurationMin > 0)
            recordDeadline = std::chrono::steady_clock::now() +
                             std::chrono::minutes(config_.chunkDurationMin) +
                             std::chrono::seconds(15);
        while (true)
        {
            if (cancel.isCancelled())
            {
                TerminateProcess(pi.hProcess, 1);
                break;
            }

            if (std::chrono::steady_clock::now() >= recordDeadline)
            {
                log_->info("External recorder exceeded the chunk deadline; finalizing now");
                stoppedByStatus_.store(true);
                TerminateProcess(pi.hProcess, 0);
                break;
            }

            if (statusCheckCb_ && std::chrono::steady_clock::now() >= nextStatusCheck)
            {
                nextStatusCheck = std::chrono::steady_clock::now() + std::chrono::seconds(15);
                Status status = statusCheckCb_();
                const bool ended = status == Status::Private || status == Status::Offline ||
                                   status == Status::LongOffline || status == Status::Online ||
                                   status == Status::NotExist || status == Status::Deleted;
                nonRecordableChecks = ended ? nonRecordableChecks + 1 : 0;
                if ((status == Status::NotExist || status == Status::Deleted) ||
                    nonRecordableChecks >= 2)
                {
                    log_->info("Model is no longer live ({}); finalizing external recording",
                               statusToString(status));
                    stoppedByStatus_.store(true);
                    TerminateProcess(pi.hProcess, 0);
                    break;
                }
            }

            DWORD avail = 0;
            PeekNamedPipe(hReadPipe, nullptr, 0, nullptr, &avail, nullptr);
            if (avail > 0)
            {
                if (ReadFile(hReadPipe, buf, std::min<DWORD>(avail, sizeof(buf) - 1), &bytesRead, nullptr) && bytesRead > 0)
                {
                    buf[bytesRead] = '\0';
                    // Log each line
                    std::string output(buf, bytesRead);
                    auto pos = output.find('\n');
                    while (pos != std::string::npos)
                    {
                        auto line = output.substr(0, pos);
                        if (!line.empty() && line.back() == '\r')
                            line.pop_back();
                        if (!line.empty())
                            logExternalLine(line);
                        output = output.substr(pos + 1);
                        pos = output.find('\n');
                    }
                    if (!output.empty())
                        logExternalLine(output);
                }
            }

            // Check if process exited
            DWORD exitCode;
            if (GetExitCodeProcess(pi.hProcess, &exitCode) && exitCode != STILL_ACTIVE)
                break;

            std::this_thread::sleep_for(std::chrono::milliseconds(100));
        }

        // TerminateProcess is asynchronous: the process handle can remain
        // signalled later than the API call returns, and its media files stay
        // locked until then.  Wait before probing/muxing the sidecars.
        const DWORD waitResult = WaitForSingleObject(pi.hProcess, 15000);
        if (waitResult == WAIT_TIMEOUT)
            log_->warn("Timed out waiting for N_m3u8DL-RE to release output files");

        DWORD exitCode = 1;
        GetExitCodeProcess(pi.hProcess, &exitCode);
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
        CloseHandle(hReadPipe);

        return static_cast<int>(exitCode);
    }
#else
    int NM3U8DLRecorder::runProcess(const std::vector<std::string> &args,
                                    CancellationToken &cancel,
                                    const std::string &pipeEnv)
    {
        // Build argv for execvp
        std::vector<const char *> argv;
        for (const auto &a : args)
            argv.push_back(a.c_str());
        argv.push_back(nullptr);

        int pipefd[2];
        if (pipe(pipefd) == -1)
        {
            log_->error("Failed to create pipe for N_m3u8DL-RE");
            return -1;
        }

        pid_t pid = fork();
        if (pid == -1)
        {
            close(pipefd[0]);
            close(pipefd[1]);
            log_->error("Failed to fork N_m3u8DL-RE process");
            return -1;
        }

        if (pid == 0)
        {
            // Child
            close(pipefd[0]);
            dup2(pipefd[1], STDOUT_FILENO);
            dup2(pipefd[1], STDERR_FILENO);
            close(pipefd[1]);
            if (!pipeEnv.empty())
                setenv("N_M3U8DL_NO_FFMPEG_PIPE", pipeEnv.c_str(), 1);
            execvp(argv[0], const_cast<char *const *>(argv.data()));
            _exit(127);
        }

        // Parent
        close(pipefd[1]);

        // Set pipe to non-blocking
        int flags = fcntl(pipefd[0], F_GETFL, 0);
        fcntl(pipefd[0], F_SETFL, flags | O_NONBLOCK);

        char buf[4096];
        std::string lineBuffer;
        int nonRecordableChecks = 0;
        auto nextStatusCheck = std::chrono::steady_clock::now() + std::chrono::seconds(15);
        auto recordDeadline = std::chrono::steady_clock::time_point::max();
        if (config_.recordingMode == 2 && config_.chunkDurationMin > 0)
            recordDeadline = std::chrono::steady_clock::now() +
                             std::chrono::minutes(config_.chunkDurationMin) +
                             std::chrono::seconds(15);

        int finalStatus = 0;
        bool childReaped = false;
        auto terminateAndReap = [&]()
        {
            kill(pid, SIGTERM);
            for (int i = 0; i < 30; ++i)
            {
                pid_t waited = waitpid(pid, &finalStatus, WNOHANG);
                if (waited == pid || (waited < 0 && errno == ECHILD))
                {
                    childReaped = true;
                    return;
                }
                std::this_thread::sleep_for(std::chrono::milliseconds(500));
            }

            log_->warn("N_m3u8DL-RE did not exit after SIGTERM; forcing shutdown");
            kill(pid, SIGKILL);
            while (waitpid(pid, &finalStatus, 0) < 0 && errno == EINTR)
            {
            }
            childReaped = true;
        };

        while (true)
        {
            if (cancel.isCancelled())
            {
                terminateAndReap();
                break;
            }

            if (std::chrono::steady_clock::now() >= recordDeadline)
            {
                log_->info("External recorder exceeded the chunk deadline; finalizing now");
                stoppedByStatus_.store(true);
                terminateAndReap();
                break;
            }

            if (statusCheckCb_ && std::chrono::steady_clock::now() >= nextStatusCheck)
            {
                nextStatusCheck = std::chrono::steady_clock::now() + std::chrono::seconds(15);
                Status currentStatus = statusCheckCb_();
                const bool ended = currentStatus == Status::Private ||
                                   currentStatus == Status::Offline ||
                                   currentStatus == Status::LongOffline ||
                                   currentStatus == Status::Online ||
                                   currentStatus == Status::NotExist ||
                                   currentStatus == Status::Deleted;
                nonRecordableChecks = ended ? nonRecordableChecks + 1 : 0;
                if ((currentStatus == Status::NotExist || currentStatus == Status::Deleted) ||
                    nonRecordableChecks >= 2)
                {
                    log_->info("Model is no longer live ({}); finalizing external recording",
                               statusToString(currentStatus));
                    stoppedByStatus_.store(true);
                    terminateAndReap();
                    break;
                }
            }

            struct pollfd pfd{pipefd[0], POLLIN, 0};
            int ret = poll(&pfd, 1, 200); // 200ms timeout

            if (ret > 0 && (pfd.revents & POLLIN))
            {
                ssize_t n = read(pipefd[0], buf, sizeof(buf) - 1);
                if (n > 0)
                {
                    buf[n] = '\0';
                    lineBuffer.append(buf, n);

                    // Process complete lines
                    size_t pos;
                    while ((pos = lineBuffer.find('\n')) != std::string::npos)
                    {
                        auto line = lineBuffer.substr(0, pos);
                        if (!line.empty() && line.back() == '\r')
                            line.pop_back();
                        if (!line.empty())
                            logExternalLine(line);
                        lineBuffer = lineBuffer.substr(pos + 1);
                    }
                }
                else if (n == 0)
                {
                    break; // EOF
                }
            }

            // Check if child exited
            int status;
            pid_t result = waitpid(pid, &status, WNOHANG);
            if (result == pid)
            {
                // Drain remaining output
                while (true)
                {
                    ssize_t n = read(pipefd[0], buf, sizeof(buf) - 1);
                    if (n <= 0)
                        break;
                    buf[n] = '\0';
                    lineBuffer.append(buf, n);
                }
                if (!lineBuffer.empty())
                    logExternalLine(lineBuffer);

                close(pipefd[0]);
                return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
            }
        }

        // Status/deadline/cancellation all use the same bounded reap path, so a
        // misbehaving external process can never hang the recorder forever.
        if (!childReaped)
        {
            while (waitpid(pid, &finalStatus, 0) < 0 && errno == EINTR)
            {
            }
        }
        close(pipefd[0]);
        return WIFEXITED(finalStatus) ? WEXITSTATUS(finalStatus) : -1;
    }
#endif

    NM3U8DLResult NM3U8DLRecorder::record(
        const std::string &hlsUrl,
        const std::string &outputPath,
        CancellationToken &cancel,
        const std::string &userAgent,
        const std::map<std::string, std::string> &headers,
        const std::string &proxyUrl)
    {
        NM3U8DLResult result;
        stoppedByStatus_.store(false);

        fs::path outPath(outputPath);
        std::string outputDir = outPath.parent_path().string();
        std::string outputName = outPath.stem().string();

        // Ensure output directory exists
        std::error_code ec;
        fs::create_directories(outputDir, ec);

        // hlsUrl commonly contains a short-lived signed token.  Do not put it
        // in logs (or crash reports); the model/output path is sufficient.
        log_->info("Starting N_m3u8DL-RE recording → {}", outputPath);

        auto args = buildArgs(hlsUrl, outputDir, outputName, userAgent, headers, proxyUrl);

        // Disable FFmpeg pipe so N_m3u8DL-RE uses binary merge, producing
        // separate .mp4 (video) and .m4a (audio) files with broadcast
        // timestamps preserved. We handle muxing ourselves with A/V offset
        // correction for perfect sync.
        std::string pipeEnvStr = "1";

        // Do not log signed stream URLs, headers, or proxy credentials.
        log_->debug("Launching N_m3u8DL-RE with {} arguments", args.size());

        int exitCode = runProcess(args, cancel, pipeEnvStr);

        if (cancel.isCancelled() || stoppedByStatus_.load())
        {
            log_->info("N_m3u8DL-RE recording stopped; finalizing partial output");
            result.success = true; // partial recording is still valid
        }
        else if (exitCode == 0)
        {
            log_->info("N_m3u8DL-RE recording completed successfully");
            result.success = true;
        }
        else
        {
            if (exitCode == 127)
                log_->error("N_m3u8DL-RE binary not found or cannot execute: {}",
                            config_.n_m3u8dlPath.string());
            else
                log_->error("N_m3u8DL-RE exited with code {}", exitCode);
            result.error = "N_m3u8DL-RE exited with code " + std::to_string(exitCode);
        }

        // --- Post-recording: mux split A/V sidecar files with offset correction ---
        fs::path videoSidecar = fs::path(outputDir) / (outputName + ".mp4");
        fs::path audioSidecar = fs::path(outputDir) / (outputName + ".m4a");
        fs::path desiredPath(outputPath);
        bool isMp4 = desiredPath.extension() == ".mp4";

        if (fs::exists(videoSidecar, ec) && fs::exists(audioSidecar, ec))
        {
            // Probe in-process so shell/path parsing can never break on model
            // names containing spaces, brackets, ampersands, or quotes.
            double vStart = probeStartTime(videoSidecar);
            double aStart = probeStartTime(audioSidecar);
            const bool timestampsUsable = std::isfinite(vStart) && std::isfinite(aStart);
            double delta = timestampsUsable ? std::abs(aStart - vStart) : 0.0;
            // Very large deltas indicate unrelated/invalid input epochs rather
            // than real capture skew. Do not create minutes of blank lead-in.
            const bool applyOffset = timestampsUsable && delta > 0.001 && delta <= 30.0;

            if (timestampsUsable)
                log_->info("Split A/V: video_start={:.3f}s audio_start={:.3f}s delta={:.3f}s",
                           vStart, aStart, delta);
            else
                log_->warn("Could not probe split A/V start timestamps; regenerating timestamps");

            fs::path videoInput = videoSidecar;

            fs::path muxTemporary = fs::path(outputDir) /
                                    (outputName + ".muxing" + desiredPath.extension().string());
            fs::remove(muxTemporary, ec);

            std::string d = std::to_string(delta);
            std::vector<std::string> muxArgs = {
                config_.ffmpegPath.string(), "-y", "-hide_banner", "-loglevel", "error",
                "-fflags", "+genpts"};
            if (applyOffset && aStart > vStart)
            {
                // Audio started later: delay it instead of trimming video at a
                // non-keyframe (which can appear as a static first frame).
                log_->info("Delaying audio by {:.3f}s to preserve video keyframes", delta);
                muxArgs.insert(muxArgs.end(), {"-i", videoInput.string(),
                                               "-itsoffset", d, "-i", audioSidecar.string()});
            }
            else if (applyOffset && vStart > aStart)
            {
                log_->info("Delaying video by {:.3f}s to preserve the first keyframe", delta);
                muxArgs.insert(muxArgs.end(), {"-itsoffset", d, "-i", videoInput.string(),
                                               "-i", audioSidecar.string()});
            }
            else
            {
                muxArgs.insert(muxArgs.end(), {"-i", videoInput.string(),
                                               "-i", audioSidecar.string()});
            }
            muxArgs.insert(muxArgs.end(), {"-map", "0:v:0", "-map", "1:a:0",
                                           "-map_metadata", "0", "-map_chapters", "0",
                                           "-c", "copy", "-shortest",
                                           "-avoid_negative_ts", "make_zero",
                                           "-max_interleave_delta", "5000000"});
            if (isMp4)
                muxArgs.insert(muxArgs.end(), {"-movflags", "+faststart"});
            else
                muxArgs.insert(muxArgs.end(), {"-reserve_index_space", "1048576"});
            muxArgs.push_back(muxTemporary.string());

            log_->info("Post-muxing split A/V sidecars");
            int muxRc = runExternalCommand(muxArgs);

            auto validationLog = [this](const std::string &message)
            {
                log_->warn("Post-mux {}", message);
            };
            const bool verified = muxRc == 0 && fs::exists(muxTemporary, ec) &&
                                  isMediaPlaybackReady(muxTemporary.string(), true, validationLog);

            if (verified && promoteVerifiedFile(muxTemporary, desiredPath, log_))
            {
                result.outputPath = outputPath;
                result.bytesWritten = fs::file_size(outputPath, ec);
                log_->info("Post-mux complete: {} ({} bytes)",
                           desiredPath.filename().string(), result.bytesWritten);
                if (videoInput != desiredPath)
                    fs::remove(videoInput, ec);
                fs::remove(audioSidecar, ec);
            }
            else
            {
                fs::remove(muxTemporary, ec);
                log_->warn("Post-mux failed validation or replacement (exit {}); keeping sidecar files",
                           muxRc);
                result.outputPath = videoInput.string();
                result.bytesWritten = fs::file_size(videoInput, ec);
            }
        }
        else if (fs::exists(videoSidecar, ec))
        {
            // Single-track stream (no audio sidecar)
            if (videoSidecar.string() != outputPath)
            {
                fs::path muxTemporary = fs::path(outputDir) /
                                        (outputName + ".muxing" + desiredPath.extension().string());
                fs::remove(muxTemporary, ec);
                std::vector<std::string> muxArgs = {
                    config_.ffmpegPath.string(), "-y", "-hide_banner", "-loglevel", "error",
                    "-fflags", "+genpts", "-i", videoSidecar.string(),
                    "-map", "0:v:0", "-map_metadata", "0", "-map_chapters", "0",
                    "-c", "copy", "-avoid_negative_ts", "make_zero",
                    "-max_interleave_delta", "5000000"};
                if (isMp4)
                    muxArgs.insert(muxArgs.end(), {"-movflags", "+faststart"});
                else
                    muxArgs.insert(muxArgs.end(), {"-reserve_index_space", "1048576"});
                muxArgs.push_back(muxTemporary.string());
                int rc = runExternalCommand(muxArgs);
                auto validationLog = [this](const std::string &message)
                {
                    log_->warn("Video-only mux {}", message);
                };
                const bool verified = rc == 0 && fs::exists(muxTemporary, ec) &&
                                      isMediaPlaybackReady(muxTemporary.string(), false, validationLog);
                if (verified && promoteVerifiedFile(muxTemporary, desiredPath, log_))
                {
                    if (videoSidecar != desiredPath)
                        fs::remove(videoSidecar, ec);
                    result.outputPath = outputPath;
                    result.bytesWritten = fs::file_size(outputPath, ec);
                }
                else
                {
                    fs::remove(muxTemporary, ec);
                    result.outputPath = videoSidecar.string();
                    result.bytesWritten = fs::file_size(videoSidecar, ec);
                }
            }
            else
            {
                result.outputPath = videoSidecar.string();
                result.bytesWritten = fs::file_size(videoSidecar, ec);
            }
        }
        else
        {
            // Fallback: scan for any output file
            for (const auto &ext : {".mkv", ".mp4", ".ts"})
            {
                fs::path candidate = fs::path(outputDir) / (outputName + ext);
                if (fs::exists(candidate, ec))
                {
                    result.outputPath = candidate.string();
                    result.bytesWritten = fs::file_size(candidate, ec);
                    break;
                }
            }
        }

        // Clean up temp directory
        fs::path tmpDir = fs::path(outputDir) / ".tmp_nm3u8dl";
        if (fs::exists(tmpDir, ec))
            fs::remove_all(tmpDir, ec);

        return result;
    }

} // namespace sm

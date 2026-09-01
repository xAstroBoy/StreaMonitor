// ─────────────────────────────────────────────────────────────────
// StreaMonitor C++ — CLI Entry Point
// Interactive command-line monitoring and control
// ─────────────────────────────────────────────────────────────────

#include "core/types.h"
#include "config/config.h"
#include "core/site_plugin.h"
#include "core/bot_manager.h"
#include "net/http_client.h"
#include "web/web_server.h"

#include <spdlog/spdlog.h>
#include <spdlog/sinks/stdout_color_sinks.h>
#include <spdlog/sinks/rotating_file_sink.h>
#include <spdlog/sinks/ringbuffer_sink.h>

#include <iostream>
#include <sstream>
#include <fstream>
#include <string>
#include <vector>
#include <algorithm>
#include <csignal>
#include <thread>
#include <chrono>
#include <iomanip>

// Include all site plugins so they auto-register
#include "sites/chaturbate.h"
#include "sites/camsoda.h"
#include "sites/bongacams.h"
#include "sites/stripchat.h"
#include "sites/cam4.h"
#include "sites/cherrytv.h"
#include "sites/dreamcam.h"
#include "sites/flirt4free.h"
#include "sites/xlovecam.h"
#include "sites/fanslylive.h"
#include "sites/myfreecams.h"
#include "sites/streamate.h"
#include "sites/camscom.h"
#include "sites/amateurtv.h"
#include "sites/manyvids.h"
#include "sites/sexchathu.h"
#include "sites/stripchatvr.h"
#include "sites/dreamcamvr.h"

extern "C"
{
#include <libavformat/avformat.h>
#include <libavutil/log.h>
}

static std::atomic<bool> g_shutdown{false};
static std::shared_ptr<spdlog::sinks::ringbuffer_sink_mt> g_logRingBuffer;

static void signalHandler(int sig)
{
    std::cout << "\nReceived signal, shutting down...\n";
    g_shutdown.store(true);
    // Close stdin to unblock std::getline() in the command loop
    std::fclose(stdin);
}

static void initLogging()
{
    // Put log file in STRMNTR_CONFIG_DIR if set (Docker volume),
    // otherwise fall back to current directory.
    std::filesystem::path logPath = "streamonitor.log";
    const char *cfgDir = std::getenv("STRMNTR_CONFIG_DIR");
    if (cfgDir && cfgDir[0])
    {
        auto dir = std::filesystem::path(cfgDir);
        std::filesystem::create_directories(dir);
        logPath = dir / "streamonitor.log";
    }

    auto console = std::make_shared<spdlog::sinks::stdout_color_sink_mt>();
    console->set_pattern("[%H:%M:%S] [%^%l%$] [%n] %v");

    auto file = std::make_shared<spdlog::sinks::rotating_file_sink_mt>(
        logPath.string(), 10 * 1024 * 1024, 3);
    file->set_pattern("[%Y-%m-%d %H:%M:%S.%e] [%l] [%n] %v");

    g_logRingBuffer = std::make_shared<spdlog::sinks::ringbuffer_sink_mt>(500);
    g_logRingBuffer->set_pattern("[%H:%M:%S] [%l] %v");

    auto logger = std::make_shared<spdlog::logger>("sm",
                                                   spdlog::sinks_init_list{console, file, g_logRingBuffer});
    logger->set_level(spdlog::level::info);
    logger->flush_on(spdlog::level::info);
    spdlog::set_default_logger(logger);
}

// ─────────────────────────────────────────────────────────────────
// ANSI colors
// ─────────────────────────────────────────────────────────────────
namespace ansi
{
    const char *reset = "\033[0m";
    const char *red = "\033[31m";
    const char *green = "\033[32m";
    const char *yellow = "\033[33m";
    const char *blue = "\033[34m";
    const char *magenta = "\033[35m";
    const char *cyan = "\033[36m";
    const char *white = "\033[37m";
    const char *gray = "\033[90m";
    const char *bold = "\033[1m";
}

static const char *statusColorAnsi(sm::Status s)
{
    switch (s)
    {
    case sm::Status::Public:
        return ansi::green;
    case sm::Status::Private:
        return ansi::magenta;
    case sm::Status::Offline:
        return ansi::yellow;
    case sm::Status::LongOffline:
        return ansi::gray;
    case sm::Status::Online:
        return ansi::cyan;
    case sm::Status::Error:
        return ansi::red;
    case sm::Status::RateLimit:
        return ansi::red;
    case sm::Status::NotExist:
        return ansi::red;
    case sm::Status::NotRunning:
        return ansi::gray;
    default:
        return ansi::white;
    }
}

static std::string formatBytes(uint64_t bytes)
{
    const char *units[] = {"B", "KB", "MB", "GB", "TB"};
    int unit = 0;
    double size = (double)bytes;
    while (size >= 1024.0 && unit < 4)
    {
        size /= 1024.0;
        unit++;
    }
    char buf[32];
    snprintf(buf, sizeof(buf), "%.1f %s", size, units[unit]);
    return buf;
}

static std::vector<std::string> split(const std::string &s)
{
    std::vector<std::string> tokens;
    std::istringstream iss(s);
    std::string tok;
    while (iss >> tok)
        tokens.push_back(tok);
    return tokens;
}

// ─────────────────────────────────────────────────────────────────
// Status display
// ─────────────────────────────────────────────────────────────────
static void printStatus(sm::BotManager &manager)
{
    auto states = manager.getAllStates();

    std::cout << "\n"
              << ansi::bold << ansi::cyan
              << "╔══════════════════════════════════════════════════════════════════╗\n"
              << "║                     StreaMonitor v2.0                           ║\n"
              << "╚══════════════════════════════════════════════════════════════════╝\n"
              << ansi::reset;

    // Header
    std::cout << ansi::bold
              << std::left << std::setw(22) << "  Username"
              << std::setw(14) << "Site"
              << std::setw(14) << "Status"
              << std::setw(10) << "Running"
              << std::setw(10) << "REC"
              << std::setw(12) << "Size"
              << ansi::reset << "\n";
    std::cout << "  " << std::string(80, '-') << "\n";

    size_t online = 0, recording = 0;
    for (const auto &st : states)
    {
        const char *col = statusColorAnsi(st.status);

        std::cout << "  "
                  << std::left << std::setw(22) << st.username
                  << std::setw(14) << st.siteSlug
                  << col << std::setw(14) << sm::statusToString(st.status) << ansi::reset
                  << std::setw(10) << (st.running ? "yes" : "no");

        if (st.recording)
        {
            std::cout << ansi::red << std::setw(10) << "REC" << ansi::reset;
            uint64_t bytes = st.recordingStats.bytesWritten;
            std::cout << std::setw(12) << formatBytes(bytes);
            recording++;
        }
        else
        {
            std::cout << std::setw(10) << "-"
                      << std::setw(12) << "-";
        }

        if (st.status == sm::Status::Public || st.status == sm::Status::Online)
            online++;

        std::cout << "\n";
    }

    std::cout << "  " << std::string(80, '-') << "\n";
    std::cout << ansi::bold
              << "  Total: " << states.size()
              << " | " << ansi::green << "Online: " << online << ansi::reset
              << ansi::bold << " | " << ansi::red << "Recording: " << recording
              << ansi::reset << "\n\n";
}

static void printHelp()
{
    std::cout << ansi::bold << ansi::cyan << "\nAvailable Commands:\n"
              << ansi::reset
              << "  " << ansi::bold << "add" << ansi::reset << " <username> <site>   - Add a model to monitor\n"
              << "  " << ansi::bold << "remove" << ansi::reset << " <username>        - Remove a model\n"
              << "  " << ansi::bold << "start" << ansi::reset << " <username|*>       - Start monitoring\n"
              << "  " << ansi::bold << "stop" << ansi::reset << " <username|*>        - Stop monitoring\n"
              << "  " << ansi::bold << "restart" << ansi::reset << " <username>       - Restart a bot\n"
              << "  " << ansi::bold << "move" << ansi::reset << " <username|*>        - Move files to unprocessed folder\n"
              << "  " << ansi::bold << "resync" << ansi::reset << " <username|*>      - Force status recheck & restart\n"
              << "  " << ansi::bold << "status" << ansi::reset << "                   - Show status table\n"
              << "  " << ansi::bold << "sites" << ansi::reset << "                    - List available sites\n"
              << "  " << ansi::bold << "save" << ansi::reset << "                     - Save config\n"
              << "  " << ansi::bold << "import" << ansi::reset << " <path>             - Import Python SM config.json\n"
              << "  " << ansi::bold << "config" << ansi::reset << "                   - Show current config\n"
              << "  " << ansi::bold << "set" << ansi::reset << " <key> <value>        - Change a setting (e.g. set container mkv)\n"
              << "  " << ansi::bold << "web" << ansi::reset << "                      - Toggle web dashboard / show URL\n"
              << "  " << ansi::bold << "cls" << ansi::reset << "                      - Clear screen\n"
              << "  " << ansi::bold << "quit" << ansi::reset << "                     - Stop all and exit\n"
              << "  " << ansi::bold << "help" << ansi::reset << "                     - Show this help\n\n";
}

// ─────────────────────────────────────────────────────────────────
// Main
// ─────────────────────────────────────────────────────────────────
int cliMain(int argc, char **argv)
try
{
#ifndef _WIN32
    {
        // Use sigaction without SA_RESTART so blocking std::getline can be
        // interrupted by Ctrl+C and the CLI exits promptly.
        struct sigaction sa{};
        sa.sa_handler = signalHandler;
        sigemptyset(&sa.sa_mask);
        sa.sa_flags = 0;
        sigaction(SIGINT, &sa, nullptr);
        sigaction(SIGTERM, &sa, nullptr);
    }
#else
    std::signal(SIGINT, signalHandler);
    std::signal(SIGTERM, signalHandler);
#endif

    initLogging();
    spdlog::info("StreaMonitor v2.0 starting (CLI mode)");

    avformat_network_init();
    av_log_set_level(AV_LOG_WARNING);
    sm::HttpClient::globalInit();

    // Load config
    sm::AppConfig config;
    config.loadFromEnv();

    // Load persisted app settings (overrides env where set)
    std::filesystem::path appConfigPath = config.configDir / "app_config.json";
    if (std::filesystem::exists(appConfigPath))
    {
        config.loadFromFile(appConfigPath);
        spdlog::info("Loaded app settings from {}", appConfigPath.string());
    }

    // Apply configured log level globally
    {
        spdlog::level::level_enum lvl = spdlog::level::info;
        if (config.logLevel == "trace")
            lvl = spdlog::level::trace;
        if (config.logLevel == "debug")
            lvl = spdlog::level::debug;
        else if (config.logLevel == "warn")
            lvl = spdlog::level::warn;
        else if (config.logLevel == "error")
            lvl = spdlog::level::err;
        else if (config.logLevel == "quiet" || config.logLevel == "off" || config.logLevel == "none")
            lvl = spdlog::level::off;
        spdlog::set_level(lvl);
        spdlog::apply_all([lvl](std::shared_ptr<spdlog::logger> l)
                          { l->set_level(lvl); });
    }

    sm::ModelConfigStore configStore;
    std::filesystem::path configPath = config.configDir / "config.json";
    // Always call load() so lastPath_ is set for subsequent save() calls,
    // even if the file doesn't exist yet (first launch). (Fixes #46)
    configStore.load(configPath);
    spdlog::info("Loaded {} model configs", configStore.getAll().size());

    // Print sites
    auto &registry = sm::SiteRegistry::instance();
    std::cout << ansi::cyan << "Registered sites: " << ansi::reset;
    for (const auto &name : registry.siteNames())
    {
        std::cout << name << " ";
    }
    std::cout << "\n";

    // Create manager
    sm::BotManager manager(config, configStore);

    // Load bots from config (respects per-model running flag for autoStart)
    manager.loadFromConfig();

    // Auto-start
    bool autostart = true;
    bool webOverride = false;
    bool webEnabled = config.webEnabled;
    for (int i = 1; i < argc; i++)
    {
        std::string arg(argv[i]);
        if (arg == "--no-autostart")
            autostart = false;
        else if (arg == "--web")
        {
            webEnabled = true;
            webOverride = true;
        }
        else if (arg == "--no-web")
        {
            webEnabled = false;
            webOverride = true;
        }
        else if (arg == "--port" && i + 1 < argc)
        {
            config.webPort = std::stoi(argv[++i]);
        }
        else if (arg == "--host" && i + 1 < argc)
        {
            config.webHost = argv[++i];
        }
        else if (arg == "--help" || arg == "-h")
        {
            std::cout << "StreaMonitor v2.0 - Stream Monitor & Recorder\n\n"
                      << "Usage: StreaMonitor --cli [options]\n\n"
                      << "Options:\n"
                      << "  --cli              Run in headless CLI mode (default: GUI)\n"
                      << "  --web              Enable web dashboard (default: on)\n"
                      << "  --no-web           Disable web dashboard\n"
                      << "  --port <port>      Web server port (default: 5000)\n"
                      << "  --host <host>      Web server host (default: 0.0.0.0)\n"
                      << "  --no-autostart     Don't auto-start monitoring\n"
                      << "  -h, --help         Show this help\n";
            return 0;
        }
    }

    if (autostart)
        manager.startAll();

    // Start web server if enabled
    std::unique_ptr<sm::WebServer> webServer;
    if (webEnabled)
    {
        webServer = std::make_unique<sm::WebServer>(manager, config, configStore);
        webServer->setLogRingBuffer(g_logRingBuffer);
        if (webServer->start())
        {
            std::cout << ansi::green << "🌐 Web dashboard running:\n"
                      << "   Local:   " << webServer->getLocalUrl() << "\n"
                      << "   Network: " << webServer->getNetworkUrl() << "\n"
                      << ansi::reset;
        }
        else
        {
            std::cout << ansi::red << "Failed to start web server\n"
                      << ansi::reset;
        }
    }
    else
    {
        std::cout << ansi::yellow << "Web dashboard disabled (use --web to enable)\n"
                  << ansi::reset;
    }

    printHelp();
    printStatus(manager);

    // Command loop
    std::string line;
    while (!g_shutdown.load())
    {
        std::cout << ansi::bold << ansi::cyan << "sm> " << ansi::reset;
        std::cout.flush();

        if (!std::getline(std::cin, line))
            break;
        if (line.empty())
            continue;

        auto tokens = split(line);
        if (tokens.empty())
            continue;

        const std::string &cmd = tokens[0];

        if (cmd == "quit" || cmd == "exit" || cmd == "q")
        {
            break;
        }
        else if (cmd == "help" || cmd == "h" || cmd == "?")
        {
            printHelp();
        }
        else if (cmd == "status" || cmd == "s")
        {
            printStatus(manager);
        }
        else if (cmd == "sites")
        {
            std::cout << "Available sites:\n";
            for (const auto &name : registry.siteNames())
            {
                std::cout << "  - " << name << "\n";
            }
        }
        else if (cmd == "add")
        {
            if (tokens.size() < 3)
            {
                std::cout << ansi::red << "Usage: add <username> <site>\n"
                          << ansi::reset;
            }
            else
            {
                // SC* alias: adds both SC (StripChat) and SCVR (StripChatVR)
                std::string siteArg = tokens[2];
                std::string siteLower = siteArg;
                std::transform(siteLower.begin(), siteLower.end(), siteLower.begin(), ::tolower);

                std::vector<std::string> sitesToAdd;
                if (siteLower == "sc*")
                {
                    sitesToAdd = {"SC", "SCVR"};
                    std::cout << ansi::cyan << "SC* combo: adding both SC and SCVR\n"
                              << ansi::reset;
                }
                else
                {
                    sitesToAdd = {siteArg};
                }

                for (const auto &site : sitesToAdd)
                {
                    try
                    {
                        manager.addBot(tokens[1], site);
                        std::cout << ansi::green << "Added " << tokens[1]
                                  << " [" << site << "]\n"
                                  << ansi::reset;
                    }
                    catch (const std::exception &e)
                    {
                        std::cout << ansi::red << "Error adding [" << site << "]: " << e.what() << "\n"
                                  << ansi::reset;
                    }
                }
            }
        }
        else if (cmd == "remove" || cmd == "rm")
        {
            if (tokens.size() < 2)
            {
                std::cout << ansi::red << "Usage: remove <username>\n"
                          << ansi::reset;
            }
            else
            {
                // Find the site for this username
                auto states = manager.getAllStates();
                bool found = false;
                for (const auto &st : states)
                {
                    if (st.username == tokens[1])
                    {
                        manager.removeBot(tokens[1], st.siteSlug);
                        std::cout << ansi::yellow << "Removed " << tokens[1] << "\n"
                                  << ansi::reset;
                        found = true;
                        break;
                    }
                }
                if (!found)
                    std::cout << ansi::red << "Not found: " << tokens[1] << "\n"
                              << ansi::reset;
            }
        }
        else if (cmd == "start")
        {
            if (tokens.size() < 2 || tokens[1] == "*")
            {
                manager.startAllBots();
                std::cout << ansi::green << "Started all bots\n"
                          << ansi::reset;
            }
            else
            {
                auto states = manager.getAllStates();
                for (const auto &st : states)
                {
                    if (st.username == tokens[1])
                    {
                        manager.startBot(tokens[1], st.siteSlug);
                        std::cout << ansi::green << "Started " << tokens[1] << "\n"
                                  << ansi::reset;
                        break;
                    }
                }
            }
        }
        else if (cmd == "stop")
        {
            if (tokens.size() < 2 || tokens[1] == "*")
            {
                manager.stopAll();
                std::cout << ansi::yellow << "Stopped all bots\n"
                          << ansi::reset;
            }
            else
            {
                auto states = manager.getAllStates();
                for (const auto &st : states)
                {
                    if (st.username == tokens[1])
                    {
                        manager.stopBot(tokens[1], st.siteSlug);
                        std::cout << ansi::yellow << "Stopped " << tokens[1] << "\n"
                                  << ansi::reset;
                        break;
                    }
                }
            }
        }
        else if (cmd == "restart")
        {
            if (tokens.size() < 2)
            {
                std::cout << ansi::red << "Usage: restart <username>\n"
                          << ansi::reset;
            }
            else
            {
                auto states = manager.getAllStates();
                for (const auto &st : states)
                {
                    if (st.username == tokens[1])
                    {
                        manager.restartBot(tokens[1], st.siteSlug);
                        std::cout << ansi::cyan << "Restarted " << tokens[1] << "\n"
                                  << ansi::reset;
                        break;
                    }
                }
            }
        }
        else if (cmd == "move")
        {
            if (tokens.size() < 2)
            {
                std::cout << ansi::red << "Usage: move <username|*>\n"
                          << ansi::reset;
            }
            else if (tokens[1] == "*")
            {
                std::cout << ansi::cyan << "Moving all files to unprocessed...\n"
                          << ansi::reset;
                auto result = manager.moveAllFilesToUnprocessed();
                if (result.success)
                    std::cout << ansi::green << result.message << ansi::reset;
                else
                    std::cout << ansi::yellow << result.message << ansi::reset;
            }
            else
            {
                auto states = manager.getAllStates();
                bool found = false;
                for (const auto &st : states)
                {
                    if (st.username == tokens[1])
                    {
                        std::cout << ansi::cyan << "Moving files for " << tokens[1] << "...\n"
                                  << ansi::reset;
                        auto result = manager.moveFilesToUnprocessed(tokens[1], st.siteSlug);
                        if (result.success)
                            std::cout << ansi::green << "[" << st.siteSlug << "] "
                                      << tokens[1] << ": " << result.message << "\n"
                                      << ansi::reset;
                        else
                            std::cout << ansi::red << "[" << st.siteSlug << "] "
                                      << tokens[1] << ": " << result.message << "\n"
                                      << ansi::reset;
                        found = true;
                        break;
                    }
                }
                if (!found)
                    std::cout << ansi::red << "Not found: " << tokens[1] << "\n"
                              << ansi::reset;
            }
        }
        else if (cmd == "resync")
        {
            if (tokens.size() < 2)
            {
                std::cout << ansi::red << "Usage: resync <username|*>\n"
                          << ansi::reset;
            }
            else if (tokens[1] == "*")
            {
                std::cout << ansi::cyan << "Resyncing all bots...\n"
                          << ansi::reset;
                auto result = manager.resyncAll();
                std::cout << ansi::green << result << ansi::reset;
            }
            else
            {
                auto states = manager.getAllStates();
                bool found = false;
                for (const auto &st : states)
                {
                    if (st.username == tokens[1])
                    {
                        std::cout << ansi::cyan << "Resyncing " << tokens[1] << "...\n"
                                  << ansi::reset;
                        auto result = manager.resyncBot(tokens[1], st.siteSlug);
                        std::cout << ansi::green << "[" << st.siteSlug << "] "
                                  << tokens[1] << ": " << result << "\n"
                                  << ansi::reset;
                        found = true;
                        break;
                    }
                }
                if (!found)
                    std::cout << ansi::red << "Not found: " << tokens[1] << "\n"
                              << ansi::reset;
            }
        }
        else if (cmd == "cls" || cmd == "clear")
        {
#ifdef _WIN32
            system("cls");
#else
            system("clear");
#endif
        }
        else if (cmd == "save")
        {
            manager.saveConfig();
            std::cout << ansi::green << "Config saved\n"
                      << ansi::reset;
        }
        else if (cmd == "import")
        {
            if (tokens.size() < 2)
            {
                std::cout << ansi::yellow << "Usage: import <path-to-python-sm-config.json>\n"
                          << ansi::reset;
            }
            else
            {
                std::string importPath = tokens[1];
                // Rejoin tokens in case path has spaces
                for (size_t i = 2; i < tokens.size(); ++i)
                    importPath += " " + tokens[i];

                std::ifstream importFile(importPath);
                if (!importFile.is_open())
                {
                    std::cout << ansi::red << "Could not open file: " << importPath << "\n"
                              << ansi::reset;
                }
                else
                {
                    std::string jsonContent((std::istreambuf_iterator<char>(importFile)),
                                            std::istreambuf_iterator<char>());
                    auto result = manager.importFromPythonConfig(jsonContent);
                    std::cout << ansi::green << "Import complete: "
                              << result.imported << " imported, "
                              << result.skipped << " skipped, "
                              << result.failed << " failed\n"
                              << ansi::reset;
                    for (const auto &err : result.errors)
                    {
                        std::cout << ansi::yellow << "  - " << err << "\n"
                                  << ansi::reset;
                    }
                }
            }
        }
        else if (cmd == "config" || cmd == "cfg")
        {
            // Print current configuration
            std::cout << ansi::bold << ansi::cyan << "\nCurrent Configuration:\n"
                      << ansi::reset;
            std::cout << ansi::gray << "─────────────────────────────────────\n"
                      << ansi::reset;
            std::cout << "  downloadsDir:        " << config.downloadsDir << "\n";
            std::cout << "  container:           " << sm::getFormatInfo(config.container).extension << "\n";
            std::cout << "  wantedResolution:    " << config.wantedResolution << "\n";
            std::cout << "  filenameFormat:      " << config.filenameFormat << "\n";
            std::cout << "  recordingMode:       " << config.recordingMode << "\n";
            std::cout << "  chunkSizeMB:         " << config.chunkSizeMB << "\n";
            std::cout << "  chunkDurationMin:    " << config.chunkDurationMin << "\n";
            std::cout << "  ffmpegPath:          " << config.ffmpegPath << "\n";
            std::cout << "  logLevel:            " << config.logLevel << "\n";
            std::cout << "  minFreeDiskPercent:  " << config.minFreeDiskPercent << "\n";
            std::cout << "  thumbnailEnabled:    " << (config.thumbnailEnabled ? "true" : "false") << "\n";
            std::cout << "  thumbnailWidth:      " << config.thumbnailWidth << "\n";
            std::cout << "  thumbnailColumns:    " << config.thumbnailColumns << "\n";
            std::cout << "  thumbnailRows:       " << config.thumbnailRows << "\n";
            std::cout << "  autoRemoveNonExist:  " << (config.autoRemoveNonExistent ? "true" : "false") << "\n";
            std::cout << "  proxyEnabled:        " << (config.proxyEnabled ? "true" : "false") << "\n";
            std::cout << "  proxies:             " << config.proxies.size() << " configured\n";
            std::cout << "  webEnabled:          " << (config.webEnabled ? "true" : "false") << "\n";
            std::cout << "  webHost:             " << config.webHost << "\n";
            std::cout << "  webPort:             " << config.webPort << "\n";
            std::cout << "  encoding.encoder:    " << static_cast<int>(config.encoding.encoder) << " (0=Copy,1=x265,2=x264,3=NVENC-HEVC,4=NVENC-H264)\n";
            std::cout << "  encoding.crf:        " << config.encoding.crf << "\n";
            std::cout << "  encoding.preset:     " << config.encoding.preset << "\n";
            std::cout << "  encoding.maxWidth:   " << config.encoding.maxWidth << "\n";
            std::cout << "  encoding.maxHeight:  " << config.encoding.maxHeight << "\n";
            std::cout << "  spyPrivateEnabled:   " << (config.spyPrivateEnabled ? "true" : "false") << "\n";
            std::cout << "  enablePreviewCapture:" << (config.enablePreviewCapture ? "true" : "false") << "\n";
            std::cout << ansi::gray << "─────────────────────────────────────\n"
                      << ansi::reset;
            std::cout << ansi::gray << "Use 'set <key> <value>' to change a setting\n"
                      << ansi::reset;
        }
        else if (cmd == "set")
        {
            if (tokens.size() < 3)
            {
                std::cout << ansi::red << "Usage: set <key> <value>\n"
                          << ansi::reset
                          << "Keys: container, wantedResolution, downloadsDir, ffmpegPath,\n"
                          << "  filenameFormat, recordingMode, chunkSizeMB, chunkDurationMin,\n"
                          << "  logLevel, minFreeDiskPercent, thumbnailEnabled, thumbnailWidth,\n"
                          << "  thumbnailColumns, thumbnailRows, autoRemoveNonExistent,\n"
                          << "  proxyEnabled, webEnabled, webHost, webPort, webUsername,\n"
                          << "  webPassword, encoding.codec, encoding.crf, encoding.preset,\n"
                          << "  encoding.maxWidth, encoding.maxHeight, encoding.enableCuda,\n"
                          << "  encoding.encoder (0=Copy,1=x265,2=x264,3=NVENC-HEVC,4=NVENC-H264),\n"
                          << "  spyPrivateEnabled, enablePreviewCapture, httpTimeoutSec\n";
            }
            else
            {
                std::string key = tokens[1];
                std::string val = tokens[2];
                for (size_t i = 3; i < tokens.size(); ++i)
                    val += " " + tokens[i];

                bool ok = true;
                auto toBool = [](const std::string &s) -> bool
                {
                    return s == "true" || s == "1" || s == "on" || s == "yes";
                };

                if (key == "container")
                    config.container = sm::parseContainerFormat(val);
                else if (key == "wantedResolution")
                {
                    try
                    {
                        config.wantedResolution = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "downloadsDir")
                    config.downloadsDir = val;
                else if (key == "ffmpegPath")
                    config.ffmpegPath = val;
                else if (key == "filenameFormat")
                    config.filenameFormat = val;
                else if (key == "recordingMode")
                {
                    try
                    {
                        config.recordingMode = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "chunkSizeMB")
                {
                    try
                    {
                        config.chunkSizeMB = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "chunkDurationMin")
                {
                    try
                    {
                        config.chunkDurationMin = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "logLevel")
                {
                    config.logLevel = val;
                    spdlog::set_level(spdlog::level::from_str(val));
                }
                else if (key == "minFreeDiskPercent")
                {
                    try
                    {
                        config.minFreeDiskPercent = std::stof(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "thumbnailEnabled")
                    config.thumbnailEnabled = toBool(val);
                else if (key == "thumbnailWidth")
                {
                    try
                    {
                        config.thumbnailWidth = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "thumbnailColumns")
                {
                    try
                    {
                        config.thumbnailColumns = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "thumbnailRows")
                {
                    try
                    {
                        config.thumbnailRows = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "autoRemoveNonExistent")
                    config.autoRemoveNonExistent = toBool(val);
                else if (key == "proxyEnabled")
                    config.proxyEnabled = toBool(val);
                else if (key == "vpnEnabled")
                    config.vpnEnabled = toBool(val);
                else if (key == "webEnabled")
                    config.webEnabled = toBool(val);
                else if (key == "webHost")
                    config.webHost = val;
                else if (key == "webPort")
                {
                    try
                    {
                        config.webPort = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "webUsername")
                    config.webUsername = val;
                else if (key == "webPassword")
                    config.webPassword = val;
                else if (key == "httpTimeoutSec")
                {
                    try
                    {
                        config.httpTimeoutSec = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "encoding.encoder")
                {
                    try
                    {
                        config.encoding.encoder = static_cast<sm::EncoderType>(std::stoi(val));
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "encoding.crf")
                {
                    try
                    {
                        config.encoding.crf = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "encoding.preset")
                    config.encoding.preset = val;
                else if (key == "encoding.maxWidth")
                {
                    try
                    {
                        config.encoding.maxWidth = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "encoding.maxHeight")
                {
                    try
                    {
                        config.encoding.maxHeight = std::stoi(val);
                    }
                    catch (...)
                    {
                        ok = false;
                    }
                }
                else if (key == "encoding.enableCuda")
                    config.encoding.enableCuda = toBool(val);
                else if (key == "spyPrivateEnabled")
                    config.spyPrivateEnabled = toBool(val);
                else if (key == "enablePreviewCapture")
                    config.enablePreviewCapture = toBool(val);
                else if (key == "verifySsl")
                    config.verifySsl = toBool(val);
                else
                {
                    std::cout << ansi::red << "Unknown setting: " << key << "\n"
                              << ansi::reset;
                    ok = false;
                }

                if (ok)
                {
                    config.saveToFile(appConfigPath);
                    std::cout << ansi::green << "Set " << key << " = " << val << " (saved)\n"
                              << ansi::reset;
                }
                else if (key != "")
                {
                    std::cout << ansi::red << "Invalid value for " << key << "\n"
                              << ansi::reset;
                }
            }
        }
        else if (cmd == "web")
        {
            if (webServer && webServer->isRunning())
            {
                if (tokens.size() > 1 && tokens[1] == "off")
                {
                    webServer->stop();
                    std::cout << ansi::yellow << "Web dashboard stopped\n"
                              << ansi::reset;
                }
                else
                {
                    std::cout << ansi::green << "🌐 Web dashboard is running:\n"
                              << "   Local:   " << webServer->getLocalUrl() << "\n"
                              << "   Network: " << webServer->getNetworkUrl() << "\n"
                              << ansi::reset;
                }
            }
            else
            {
                if (tokens.size() > 1 && tokens[1] == "off")
                {
                    std::cout << ansi::gray << "Web dashboard is already off\n"
                              << ansi::reset;
                }
                else
                {
                    if (!webServer)
                    {
                        webServer = std::make_unique<sm::WebServer>(manager, config, configStore);
                        webServer->setLogRingBuffer(g_logRingBuffer);
                    }
                    if (webServer->start())
                    {
                        std::cout << ansi::green << "🌐 Web dashboard started:\n"
                                  << "   Local:   " << webServer->getLocalUrl() << "\n"
                                  << "   Network: " << webServer->getNetworkUrl() << "\n"
                                  << ansi::reset;
                    }
                    else
                    {
                        std::cout << ansi::red << "Failed to start web server\n"
                                  << ansi::reset;
                    }
                }
            }
        }
        else
        {
            std::cout << ansi::red << "Unknown command: " << cmd
                      << " (type 'help')\n"
                      << ansi::reset;
        }
    }

    // Shutdown — join all recording threads BEFORE library cleanup
    // so av_write_trailer can finalize video files with proper duration
    std::cout << ansi::yellow << "\nStopping all bots..." << ansi::reset << std::endl;
    if (webServer)
        webServer->stop();
    manager.saveConfig();
    manager.shutdown(); // stops all groups + bots, joins threads (writes trailers)

    sm::HttpClient::globalCleanup();
    avformat_network_deinit();

    std::cout << ansi::green << "Goodbye!\n"
              << ansi::reset;
    return 0;
}
catch (const std::exception &e)
{
    spdlog::error("FATAL exception in cliMain: {}", e.what());
    return 1;
}
catch (...)
{
    spdlog::error("FATAL unknown exception in cliMain");
    return 1;
}

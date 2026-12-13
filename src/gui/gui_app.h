#pragma once

// ─────────────────────────────────────────────────────────────────
// StreaMonitor C++ — ImGui GUI Application (Full Feature)
// Settings page, disk usage, cross-register, animations, preview
// ─────────────────────────────────────────────────────────────────

#include "core/bot_manager.h"
#include "config/config.h"
#include "gui/image_cache.h"
#include "gui/imgui_log_sink.h"
#include "gui/audio_player.h"
#ifdef _WIN32
#include "gui/system_tray.h"
#endif
#include <imgui.h>
#include <string>
#include <vector>
#include <deque>
#include <mutex>
#include <chrono>
#include <optional>
#include <unordered_map>
#include <unordered_set>
#include <atomic>
#include <thread>
#include <algorithm>
#include <spdlog/spdlog.h>

struct GLFWwindow;

namespace sm
{
    class WebServer; // Forward declaration for web server control

    // ── Log entry for the log viewer ────────────────────────────────
    struct LogEntry
    {
        std::string message;
        std::string level;  // "info", "warn", "error", "debug"
        std::string source; // bot name or "system"
        TimePoint time;
    };

    // ── GUI Application ─────────────────────────────────────────────
    class GuiApp
    {
    public:
        GuiApp(AppConfig &config, ModelConfigStore &configStore, BotManager &manager,
               std::shared_ptr<ImGuiLogSink> logSink = nullptr,
               WebServer *webServer = nullptr);
        ~GuiApp();

        // Run the main loop (blocks until window is closed)
        int run();
        // Ask the main loop to close the window and exit (safe from any thread).
        void requestClose();

        // Add log entry (thread-safe, called from any thread)
        void addLog(const std::string &level, const std::string &source,
                    const std::string &message);

        // Minimize-to-tray accessors (used by Win32 WndProc subclass)
        bool shouldMinimizeToTray() const { return config_.minimizeToTray; }
#ifdef _WIN32
        void setMinimizedToTray(bool v) { minimizedToTray_ = v; }
        void renderDragFrame(); // lightweight frame pump for WM_TIMER during drag/resize
#endif

        /// Notify that a display change has occurred (called from WndProc / GLFW callback)
        static void bumpDisplayChangeCount() { sDisplayChangeCount_.fetch_add(1, std::memory_order_relaxed); }

    private:
        // ── Initialization ──────────────────────────────────────────
        bool initWindow();
        void initImGui();
        void applyTheme();
        void cleanup();

        // ── Main frame rendering ────────────────────────────────────
        void renderFrame();
        void renderMenuBar();
        void renderToolbar();
        void renderModelTable();
        void renderLogPanel();
        void renderStatusBar();

        // ── Dialogs & Windows ───────────────────────────────────────
        void renderSettingsWindow();
        void renderAddModelDialog();
        void renderAboutWindow();
        void renderFFmpegMonitor();
        void renderDiskUsagePanel();
        void renderCrossRegisterWindow();
        void renderBotDetailPanel();
        void renderEditModelDialog();
        void renderStreamViewWindow();
        void renderAddToGroupPopup();

        // ── Settings sub-panels ─────────────────────────────────────
        void renderSettingsGeneral();
        void renderSettingsRecording();
        void renderSettingsFFmpeg();
        void renderSettingsNetwork();
        void renderSettingsSites();
        void renderSettingsAdvanced();
        void renderSettingsWeb();

        // ── Helpers ─────────────────────────────────────────────────
        void refreshBotStates();
        ImVec4 statusColor(Status status) const;
        const char *statusIcon(Status status) const;
        std::string formatBytes(uint64_t bytes) const;
        std::string formatDuration(double seconds) const;
        std::string formatTimeAgo(TimePoint tp) const;
        std::string formatBytesHuman(uint64_t bytes) const;
        float getStatusPulse(Status status) const;

        // ── State ───────────────────────────────────────────────────
        AppConfig &config_;
        ModelConfigStore &configStore_;
        BotManager &manager_;
        GLFWwindow *window_ = nullptr;

        // UI state — windows/panels
        bool showSettings_ = false;
        bool showAddModel_ = false;
        bool showAbout_ = false;
        bool showFFmpegMon_ = false;
        bool showLogPanel_ = false;
        bool showStreamView_ = false;
        bool showDiskUsage_ = false;
        bool showCrossRegister_ = false;
        bool showBotDetail_ = false;
        bool autoScroll_ = true;
        int selectedBot_ = -1;
        float splitRatio_ = 0.65f;

        // Pending async operations (move / resync run on background thread)
        std::optional<std::pair<std::string, std::string>> pendingMoveBot_;
        std::optional<std::pair<std::string, std::string>> pendingResyncBot_;
        std::mutex asyncResultMutex_; // protects moveResyncResult_
        std::string moveResyncResult_;
        std::atomic<bool> moveResyncDone_{false};

        // Settings tab
        int settingsTab_ = 0;

        // Settings tab visibility (hideable tabs)
        bool showTabGeneral_ = true;
        bool showTabRecording_ = true;
        bool showTabFFmpeg_ = true;
        bool showTabNetwork_ = true;
        bool showTabWebServer_ = true;
        bool showTabSites_ = true;
        bool showTabAdvanced_ = true;

        // Add model dialog state
        char addUsername_[256] = {};
        char addUrlInput_[512] = {}; // URL paste input
        int addSiteIdx_ = 0;
        bool addAlsoCounterpart_ = false; // SC<->SCVR cross-add checkbox

        // Edit model popup state
        bool showEditModel_ = false;
        char editModelUsername_[256] = {};
        int editModelSiteIdx_ = 0;
        std::string editModelOrigUser_;
        std::string editModelOrigSite_;

        // Search/filter
        char searchBuf_[256] = {};
        int filterStatus_ = 0; // 0 = all
        int filterSite_ = 0;   // 0 = all

        // Multi-select for bulk actions
        std::unordered_set<std::string> selectedRows_; // keys = lowercase usernames

        // Cross-register dialog
        char crossGroupName_[128] = {};
        char crossNewUsername_[256] = {};
        int crossNewSiteIdx_ = 0;
        char crossUsername_[256] = {};
        int crossSiteIdx_ = 0;
        std::string focusCrossRegisterGroup_; // scroll to this group when opening window
        char bulkGroupName_[128] = {};        // "Create Group" popup from bulk selection
        std::vector<std::pair<std::string, std::string>> pendingRemoveTargets_;
        std::vector<std::string> pendingRemoveGroups_;
        int pendingRemoveRecordingCount_ = 0;

        // Add-to-Group popup state (from right-click context menu)
        bool showAddToGroupPopup_ = false;
        std::string addToGroupBotUser_;  // username of bot being added
        std::string addToGroupBotSite_;  // site name of bot being added
        int addToGroupSelectedIdx_ = -1; // selected group index, -1 = new
        char addToGroupNewName_[128] = {};

        // Site filter for searchable combo popups
        char siteFilterBuf_[128] = {};

        // JSON search in bot detail panel
        char jsonSearchBuf_[128] = {};
        bool jsonShowRaw_ = false;

        // Cached bot states
        std::vector<BotState> cachedStates_;
        std::vector<CrossRegisterGroup> cachedCrossRegisterGroups_;
        std::vector<ModelGroupState> cachedGroupStates_;
        TimePoint lastRefresh_;

        // Cached disk usage
        BotManager::DiskUsageInfo cachedDiskUsage_;
        BotManager::DiskUsageInfo pendingDiskUsage_;
        std::mutex diskUsageMutex_;
        std::atomic<bool> diskRefreshInFlight_{false};
        std::atomic<bool> diskRefreshDone_{false};
        TimePoint lastDiskRefresh_;

        // Animation state
        float animTime_ = 0.0f;
        std::unordered_map<std::string, float> botAnimAlpha_; // per-bot fade animations

        // Preview thumbnail cache
        ImageCache imageCache_;

        // On-demand preview texture for detail panel (direct GL upload)
        GLuint detailPreviewTex_ = 0;
        int detailPreviewW_ = 0;
        int detailPreviewH_ = 0;
        std::string detailPreviewKey_; // "username|siteName" of current texture
        uint64_t previewVersion_ = 0;  // version counter for change detection

        // Audio player for stream view (f32 stereo 48kHz via miniaudio)
        AudioPlayer audioPlayer_;
        std::string audioStreamKey_; // "username|siteName" currently wired
        float audioVolume_ = 0.5f;   // 0..1 volume slider
        bool audioMuted_ = false;    // mute toggle

        // DPI scale factor (detected from monitor)
        float dpiScale_ = 1.0f;
        float lastDpiScale_ = 1.0f;
        bool needFontRebuild_ = false;

        // Cached LAN URL for web dashboard (detected once at startup)
        std::string cachedLanUrl_;

        // Log buffer
        std::shared_ptr<ImGuiLogSink> logSink_;
        mutable std::mutex logMutex_;
        std::deque<LogEntry> logEntries_;
        static constexpr size_t kMaxLogEntries = 10000;

        // Log panel filters (toggle per level, source search)
        bool logShowDebug_ = false; // verbose off by default
        bool logShowInfo_ = true;
        bool logShowWarn_ = true;
        bool logShowError_ = true;
        char logSourceFilter_[128] = {}; // filter by source/bot name

        // Settings edit state (mirrors AppConfig for editing)
        char editDownloadDir_[512] = {};
        int editResolution_ = 99999;
        int editContainerFmt_ = 0; // 0=MKV, 1=MP4, 2=TS
        int editPort_ = 5000;
        char editFfmpegPath_[512] = {};
        char editFilenameFormat_[256] = "{model}_{site}_{datetime}";
        char editFolderFormat_[256] = "{model} [{site}]";
        bool editAutoRemoveNonExistent_ = false;
        int editLogLevel_ = 1; // 0=debug, 1=info, 2=warn, 3=error
        bool editDirtyFlag_ = false;

        // Recording mode edit state
        int editRecordingMode_ = 0; // 0=Continuous, 1=ChunkedBySize, 2=ChunkedByDuration
        int editChunkSizeMB_ = 500;
        int editChunkDurationMin_ = 60;

        // Stripchat spy private edit state
        bool editSpyPrivateEnabled_ = false;
        char editStripchatCookies_[2048] = {};

        // Encoding config edit state (mirrors EncodingConfig)
        int editEncoderType_ = 0; // 0=Copy, 1=X265, 2=X264, 3=NVENC_HEVC, 4=NVENC_H264
        bool editEnableCuda_ = false;
        int editCrf_ = 23;           // 0-51, lower=better quality
        int editPresetIdx_ = 5;      // preset index (ultrafast..placebo)
        int editAudioBitrate_ = 128; // kbps
        bool editCopyAudio_ = true;
        int editMaxWidth_ = 0;
        int editMaxHeight_ = 0;
        int editEncoderThreads_ = 0;

        // FFmpeg tuning edit state (mirrors AppConfig::FFmpegTuning)
        int editFfmpegLiveLastSegments_ = 3;
        int editFfmpegRwTimeoutSec_ = 5;
        int editFfmpegSocketTimeoutSec_ = 5;
        int editFfmpegReconnectDelayMax_ = 10;
        int editFfmpegMaxRestarts_ = 15;
        int editFfmpegGracefulQuitTimeoutSec_ = 6;
        int editFfmpegStartupGraceSec_ = 10;
        int editFfmpegSuspectStallSec_ = 25;
        int editFfmpegStallSameTimeSec_ = 20;
        float editFfmpegSpeedLowThreshold_ = 0.80f;
        int editFfmpegSpeedLowSustainSec_ = 25;
        int editFfmpegMaxSingleLagSec_ = 12;
        int editFfmpegMaxConsecSkipLines_ = 5;
        int editFfmpegFallbackNoStderrSec_ = 35;
        int editFfmpegFallbackNoOutputSec_ = 35;
        int editFfmpegCooldownAfterStalls_ = 5;
        int editFfmpegCooldownSleepSec_ = 15;
        int editFfmpegPlaylistProbeIntervalSec_ = 8;
        char editFfmpegProbeSize_[32] = "4M";
        char editFfmpegAnalyzeDuration_[32] = "10000000";

        // Proxy edit state (batch mode)
        bool editProxyEnabled_ = false;
        int editProxyType_ = 0;          // 0=HTTP, 1=HTTPS, 2=SOCKS4, 3=SOCKS4A, 4=SOCKS5, 5=SOCKS5H
        char editProxyUrl_[512] = {};    // single proxy (legacy, kept for first-proxy display)
        char editProxyBatch_[8192] = {}; // multiline batch: one proxy per line

        // Per-site options edit state (synced from config_.siteOptions)
        // Built dynamically from available sites in renderSettingsSites()

        // System tray (Windows)
#ifdef _WIN32
        SystemTray tray_;
        bool minimizedToTray_ = false;
#endif
        bool editMinimizeToTray_ = true;
        bool editAutoStart_ = false;
        bool editIncognitoMode_ = false;
        bool editEnablePreviewCapture_ = true;
        bool editThumbnailEnabled_ = true;
        int editThumbnailWidth_ = 1280;
        int editThumbnailColumns_ = 4;
        int editThumbnailRows_ = 4;

        // Web server reference (owned by main, nullable)
        WebServer *webServer_ = nullptr;

        // Web server edit state (mirrors AppConfig web fields)
        bool editWebEnabled_ = true;
        char editWebHost_[64] = {};
        int editWebPort_ = 5000;
        char editWebUsername_[128] = {};
        char editWebPassword_[128] = {};
        char editWebNewPassword_[128] = {};

        // ── Display change detection (virtual monitor / GPU reset protection) ──
        static inline std::atomic<int> sDisplayChangeCount_{0}; // bumped by glfwMonitorCallback
        int lastDisplayChangeCount_ = 0;    // local snapshot to detect changes
        double lastDisplayChangeTime_ = 0.0; // glfwGetTime() when last change was seen
        double displayChangeBurstStart_ = 0.0; // glfwGetTime() of the first change in a burst
        bool displayChangePending_ = false;  // true = skip GL ops for grace period
        bool restoreViewportsAfterFrame_ = false; // viewports dropped for one frame after a display change
        static constexpr double kDisplayChangeGraceSec = 1.0;    // quiet time after the LAST change event
        static constexpr double kDisplayChangeMaxGraceSec = 3.0; // hard cap for a whole burst

        /// Returns false when the GL context is suspect (display change in progress).
        /// Call this before any glTexImage/glTexSubImage/glGenTextures operation.
        bool isGlContextSafe() const { return !displayChangePending_; }

        // ── Adaptive frame rate (CPU idle optimization) ─────────────
        double lastInputTime_ = 0.0;            // glfwGetTime() of last user input
        std::atomic<bool> guiDirty_{true};      // set by bot threads to wake GUI
        std::atomic<bool> shuttingDown_{false}; // set when close requested, prevents glfwPostEmptyEvent after teardown

        // Tracked background tasks — safeDetach spawns these, drainBackgroundTasks() joins them
        std::mutex bgTaskMutex_;
        std::vector<std::thread> bgTasks_;
        void drainBackgroundTasks();

        // removeBot() destroys the plugin, which joins its thread — that can
        // take seconds (HTTP timeout, finalizing/remuxing a recording).
        void removeBotAsync(const std::string &user, const std::string &site)
        {
            safeDetach([this, user, site]()
                       { manager_.removeBot(user, site); }, "remove-bot");
        }

        // ── Tracked background task launcher ────────────────────────
        // Replaces fire-and-forget std::thread::detach() with tracked
        // threads that are joined during shutdown. Prevents UAF crashes
        // from detached threads outliving GuiApp members.
        template <typename Fn>
        void safeDetach(Fn &&fn, const char *ctx = "background")
        {
            auto task = [f = std::forward<Fn>(fn), ctx, this]()
            {
                if (shuttingDown_.load())
                    return;
                try
                {
                    f();
                }
                catch (const std::exception &e)
                {
                    spdlog::error("[{}] thread exception: {}", ctx, e.what());
                }
                catch (...)
                {
                    spdlog::error("[{}] unknown thread exception", ctx);
                }
            };
            std::lock_guard lk(bgTaskMutex_);
            // Reap finished threads before adding a new one
            bgTasks_.erase(
                std::remove_if(bgTasks_.begin(), bgTasks_.end(),
                               [](std::thread &t)
                               {
                                   if (t.joinable())
                                   {
#ifdef _WIN32
                                       DWORD ret = WaitForSingleObject(t.native_handle(), 0);
                                       if (ret == WAIT_OBJECT_0)
                                       {
                                           t.join();
                                           return true;
                                       }
#endif
                                       return false;
                                   }
                                   return true;
                               }),
                bgTasks_.end());
            bgTasks_.emplace_back(std::move(task));
        }

        static void glfwCursorPosCallback(GLFWwindow *w, double, double);
        static void glfwMouseButtonCallback(GLFWwindow *w, int, int, int);
        static void glfwScrollCallback(GLFWwindow *w, double, double);
        static void glfwKeyCallback(GLFWwindow *w, int, int, int, int);
        static void glfwCharCallback(GLFWwindow *w, unsigned int);
        static void glfwWindowFocusCallback(GLFWwindow *w, int);
        void markActive();
        void renderUpdateBanner();
    };

} // namespace sm

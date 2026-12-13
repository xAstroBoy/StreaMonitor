// ─────────────────────────────────────────────────────────────────
// StreaMonitor C++ — Model Group implementation
// Cross-register cycling engine: one thread, many pairings
// ─────────────────────────────────────────────────────────────────

#include "core/model_group.h"
#include <spdlog/spdlog.h>
#include <spdlog/sinks/stdout_color_sinks.h>
#include <filesystem>

namespace sm
{

    // ─────────────────────────────────────────────────────────────────
    // Constructor / Destructor
    // ─────────────────────────────────────────────────────────────────
    ModelGroup::ModelGroup(const std::string &groupName)
        : groupName_(groupName)
    {
        state_.groupName = groupName;
    }

    ModelGroup::~ModelGroup()
    {
        requestQuit();
        if (thread_ && thread_->joinable())
        {
            thread_->request_stop();
            cancelToken_.cancel();
            thread_->join();
        }
    }

    // ─────────────────────────────────────────────────────────────────
    // Pairing management
    // ─────────────────────────────────────────────────────────────────
    bool ModelGroup::addPairing(const std::string &site, const std::string &username)
    {
        // If the cycling thread is running, stop it first so we don't
        // mutate pairings_ while the thread is iterating. (Fixes #48)
        bool wasRunning = running_.load();
        if (wasRunning)
            stop();

        // Don't add dupes
        for (const auto &p : pairings_)
        {
            if (p.site == site && p.username == username)
                return false;
        }

        auto plugin = SiteRegistry::instance().create(site, username);
        if (!plugin)
        {
            spdlog::error("[Group:{}] Unknown site '{}' for pairing '{}'",
                          groupName_, site, username);
            return false;
        }

        GroupPairing pairing;
        pairing.site = site;
        pairing.username = username;
        pairing.plugin = std::move(plugin);
        pairings_.push_back(std::move(pairing));

        updateGroupState();
        spdlog::info("[Group:{}] Added pairing: {} [{}]", groupName_, username, site);

        // Restart cycling if it was running before
        if (wasRunning && lastConfig_)
            start(*lastConfig_);

        return true;
    }

    bool ModelGroup::removePairing(const std::string &site, const std::string &username)
    {
        // If the cycling thread is running, stop it first so we don't
        // mutate pairings_ while the thread is iterating. (Fixes #48)
        bool wasRunning = running_.load();
        if (wasRunning)
            stop();

        auto it = std::find_if(pairings_.begin(), pairings_.end(),
                               [&](const GroupPairing &p)
                               {
                                   return p.site == site && p.username == username;
                               });
        if (it == pairings_.end())
            return false;

        if (it->plugin->isRunning())
            it->plugin->stop();

        pairings_.erase(it);
        updateGroupState();

        // Restart cycling if it was running before and pairings remain
        if (wasRunning && lastConfig_ && !pairings_.empty())
            start(*lastConfig_);

        return true;
    }

    bool ModelGroup::setPrimaryPairing(size_t index)
    {
        // If the cycling thread is running, stop it first so we don't
        // mutate pairings_ while the thread is iterating. (Fixes #48)
        bool wasRunning = running_.load();
        if (wasRunning)
            stop();
        if (index == 0 || index >= pairings_.size())
            return false;
        auto pairing = std::move(pairings_[index]);
        pairings_.erase(pairings_.begin() + index);
        pairings_.insert(pairings_.begin(), std::move(pairing));
        updateGroupState();
        spdlog::info("[Group:{}] Set primary: {} [{}]", groupName_,
                     pairings_[0].username, pairings_[0].site);

        // Restart cycling if it was running before
        if (wasRunning && lastConfig_)
            start(*lastConfig_);

        return true;
    }

    // ─────────────────────────────────────────────────────────────────
    // Lifecycle
    // ─────────────────────────────────────────────────────────────────
    void ModelGroup::start(const AppConfig &config)
    {
        if (running_.load())
            return;

        if (pairings_.empty())
        {
            spdlog::warn("[Group:{}] No pairings, nothing to start", groupName_);
            return;
        }

        // Configure all plugins (HTTP setup, no thread)
        for (auto &p : pairings_)
            p.plugin->configure(config);

        lastConfig_ = &config; // remember for restart after pairing changes

        running_.store(true);
        quitting_.store(false);
        cancelToken_.reset();

        {
            std::lock_guard lock(stateMutex_);
            state_.running = true;
        }

        thread_ = std::make_unique<std::jthread>([this](std::stop_token)
                                                 { threadFunc(*lastConfig_); });

        spdlog::info("[Group:{}] Started with {} pairings", groupName_, pairings_.size());
    }

    void ModelGroup::stop()
    {
        running_.store(false);
        cancelToken_.cancel();
        sleepCv_.notify_all(); // Instant wake from sleepInterruptible

        // Wait for the cycling thread to fully finish before touching state.
        // Without this, the thread continues accessing pairings_/state_ after
        // stop() returns, causing use-after-free on destruction. (Fixes #48)
        if (thread_ && thread_->joinable())
        {
            thread_->request_stop();
            thread_->join();
        }
        thread_.reset();

        {
            std::lock_guard lock(stateMutex_);
            state_.running = false;
            state_.recording = false;
            state_.activeStatus = Status::NotRunning;
            state_.activePairingIdx = -1;
        }

        emitStateChange();

        spdlog::info("[Group:{}] Stopped", groupName_);
    }

    void ModelGroup::requestQuit()
    {
        quitting_.store(true);
        running_.store(false);
        cancelToken_.cancel();
        sleepCv_.notify_all(); // Instant wake from sleepInterruptible
    }

    bool ModelGroup::isRunning() const { return running_.load(); }

    // ─────────────────────────────────────────────────────────────────
    // State access
    // ─────────────────────────────────────────────────────────────────
    ModelGroupState ModelGroup::getState() const
    {
        std::lock_guard lock(stateMutex_);
        return state_;
    }

    void ModelGroup::setStateCallback(GroupStateCallback cb)
    {
        std::lock_guard lock(stateMutex_);
        stateCallback_ = std::move(cb);
    }

    size_t ModelGroup::pairingCount() const
    {
        std::lock_guard lock(pairingsMutex_);
        return pairings_.size();
    }

    std::vector<std::pair<std::string, std::string>> ModelGroup::getPairings() const
    {
        std::lock_guard lock(pairingsMutex_);
        std::vector<std::pair<std::string, std::string>> result;
        result.reserve(pairings_.size());
        for (const auto &p : pairings_)
            result.emplace_back(p.site, p.username);
        return result;
    }

    void ModelGroup::updateGroupState()
    {
        std::lock_guard pLock(pairingsMutex_);
        std::lock_guard sLock(stateMutex_);
        state_.pairings.clear();
        for (const auto &p : pairings_)
        {
            ModelGroupState::PairingState ps;
            ps.site = p.site;
            ps.username = p.username;
            ps.lastStatus = p.lastStatus;
            ps.mobile = p.lastMobile;
            state_.pairings.push_back(std::move(ps));
        }
    }

    void ModelGroup::emitStateChange()
    {
        GroupStateCallback cb;
        ModelGroupState stateCopy;
        {
            std::lock_guard lock(stateMutex_);
            cb = stateCallback_;
            stateCopy = state_;
        }
        if (cb)
            cb(stateCopy);
    }

    // ─────────────────────────────────────────────────────────────────
    // THE CYCLING THREAD
    //
    // Algorithm:
    //   while running:
    //     for each pairing:
    //       check status (no delay between pairings)
    //       if PUBLIC → download from this one
    //       if anything else → move to next pairing immediately
    //     end for
    //     if nothing was live → sleep(sleepAllOffline_)
    //   end while
    // ─────────────────────────────────────────────────────────────────
    void ModelGroup::threadFunc(const AppConfig &config)
    {
        try
        {
            {
                std::lock_guard pLock(pairingsMutex_);
                spdlog::info("[Group:{}] Cycling thread started ({} pairings)",
                             groupName_, pairings_.size());
            }

            while (running_.load() && !quitting_.load())
            {
                bool anyLive = false;

                size_t numPairings;
                {
                    std::lock_guard pLock(pairingsMutex_);
                    numPairings = pairings_.size();
                }
                for (size_t i = 0; i < numPairings && running_.load() && !quitting_.load(); i++)
                {
                    auto &pairing = pairings_[i];

                    // Update active pairing indicator
                    {
                        std::lock_guard lock(stateMutex_);
                        state_.activePairingIdx = (int)i;
                        state_.activeSite = pairing.site;
                        state_.activeUsername = pairing.username;
                    }

                    // Check status — NO DELAY between pairings
                    Status status;
                    try
                    {
                        status = pairing.plugin->checkStatus();
                    }
                    catch (const std::exception &e)
                    {
                        spdlog::error("[Group:{}] {} [{}] checkStatus exception: {}",
                                      groupName_, pairing.username, pairing.site, e.what());
                        status = Status::RateLimit;
                    }

                    {
                        std::lock_guard pLock(pairingsMutex_);
                        pairing.lastStatus = status;
                        // API mobile hint — NOT used for dual-recording trigger.
                        // Real mobile detection happens in probeStreamMobile().
                        pairing.lastMobile = pairing.plugin->apiMobileHint();
                    }

                    // Update state for GUI
                    {
                        std::lock_guard lock(stateMutex_);
                        state_.activeStatus = status;
                        state_.activeMobile = pairing.lastMobile;
                        if (i < state_.pairings.size())
                        {
                            state_.pairings[i].lastStatus = status;
                            state_.pairings[i].mobile = pairing.lastMobile;
                        }
                    }
                    emitStateChange();

                    spdlog::debug("[Group:{}] {} [{}] → {}",
                                  groupName_, pairing.username, pairing.site,
                                  statusToString(status));

                    // ── PUBLIC → download from this pairing ─────────────
                    if (status == Status::Public)
                    {
                        anyLive = true;

                        // ── Probe actual stream resolution ──────────────
                        // Call getVideoUrl() which internally parses the
                        // master m3u8 and stores RESOLUTION= portrait flag.
                        // We use this REAL resolution to decide dual-recording,
                        // NEVER the site API's isMobile hint.
                        std::string prefetchedUrl;
                        bool probeOk = probeStreamMobile(pairing, prefetchedUrl);

                        // Read the resolution-based portrait flag
                        bool streamPortrait = pairing.plugin->lastMasterPortrait();

                        // Update lastMobile from actual stream resolution
                        {
                            std::lock_guard pLock(pairingsMutex_);
                            pairing.lastMobile = streamPortrait;
                        }
                        {
                            std::lock_guard lock(stateMutex_);
                            state_.activeMobile = streamPortrait;
                            if (i < state_.pairings.size())
                                state_.pairings[i].mobile = streamPortrait;
                        }
                        emitStateChange();

                        if (!probeOk || prefetchedUrl.empty())
                        {
                            spdlog::warn("[Group:{}] {} [{}] getVideoUrl failed, skipping",
                                         groupName_, pairing.username, pairing.site);
                            sleepInterruptible(sleepAfterDownload_.load());
                            break; // restart cycle
                        }

                        // ── Mobile dual-recording ───────────────────────
                        // If the actual stream resolution is PORTRAIT (mobile
                        // camera) and this is NOT a VR pairing, then check all
                        // other non-VR pairings — if any are also PUBLIC,
                        // download from them in parallel to capture both camera
                        // views (phone = different camera = worth recording).
                        // VR pairings are ALWAYS left alone.
                        bool mobileMulti = streamPortrait && !isVrSlug(pairing.site);
                        std::vector<std::unique_ptr<std::jthread>> parallelThreads;
                        std::vector<std::unique_ptr<CancellationToken>> parallelTokens;
                        bool startedAsMobile = streamPortrait;

                        if (mobileMulti)
                        {
                            spdlog::info("[Group:{}] {} [{}] is MOBILE (portrait stream) — checking other pairings for dual recording",
                                         groupName_, pairing.username, pairing.site);

                            const size_t dualCount = numPairings;
                            for (size_t j = 0; j < dualCount && running_.load() && !quitting_.load(); j++)
                            {
                                if (j == i)
                                    continue;
                                auto &other = pairings_[j];
                                if (isVrSlug(other.site))
                                    continue; // VR always independent

                                Status otherStatus;
                                try
                                {
                                    otherStatus = other.plugin->checkStatus();
                                }
                                catch (...)
                                {
                                    continue;
                                }
                                {
                                    std::lock_guard pLock(pairingsMutex_);
                                    other.lastStatus = otherStatus;
                                    other.lastMobile = other.plugin->apiMobileHint();
                                }

                                // Update GUI state for this pairing
                                {
                                    std::lock_guard lock(stateMutex_);
                                    if (j < state_.pairings.size())
                                    {
                                        state_.pairings[j].lastStatus = otherStatus;
                                        state_.pairings[j].mobile = other.lastMobile;
                                    }
                                }

                                if (otherStatus == Status::Public)
                                {
                                    spdlog::info("[Group:{}] {} [{}] also PUBLIC — starting parallel download",
                                                 groupName_, other.username, other.site);

                                    auto token = std::make_unique<CancellationToken>();
                                    auto *tokenPtr = token.get();
                                    size_t idx = j;
                                    parallelTokens.push_back(std::move(token));
                                    parallelThreads.push_back(std::make_unique<std::jthread>(
                                        [this, idx, &config, tokenPtr]()
                                        {
                                            downloadFromWithToken(pairings_[idx], config, *tokenPtr);
                                        }));
                                }
                            }
                        }

                        spdlog::info("[Group:{}] {} [{}] is LIVE{} — downloading",
                                     groupName_, pairing.username, pairing.site,
                                     mobileMulti ? " (MOBILE portrait, dual-recording)" : "");

                        {
                            std::lock_guard lock(stateMutex_);
                            state_.recording = true;
                        }
                        emitStateChange();

                        // ── Primary-source watcher ──────────────────────
                        // When recording from a NON-PRIMARY pairing (i > 0),
                        // periodically check if the primary (index 0) came
                        // back online. If so, cancel this download so the
                        // cycle restarts and picks up the primary.
                        std::unique_ptr<std::jthread> primaryWatcher;
                        if (i > 0 && !mobileMulti)
                        {
                            primaryWatcher = std::make_unique<std::jthread>(
                                [this, &config](std::stop_token st)
                                {
                                    spdlog::info("[Group:{}] Primary-source watcher started",
                                                 groupName_);
                                    while (!st.stop_requested() && running_.load() && !quitting_.load())
                                    {
                                        // Check every ~10 seconds
                                        for (int s = 0; s < 10 && !st.stop_requested() &&
                                                        running_.load() && !quitting_.load();
                                             s++)
                                        {
                                            std::this_thread::sleep_for(std::chrono::seconds(1));
                                        }
                                        if (st.stop_requested() || !running_.load() || quitting_.load())
                                            break;

                                        try
                                        {
                                            Status primarySt = pairings_[0].plugin->checkStatus();
                                            if (primarySt == Status::Public)
                                            {
                                                spdlog::info("[Group:{}] Primary {} [{}] is back ONLINE — "
                                                             "switching back from alternative",
                                                             groupName_, pairings_[0].username,
                                                             pairings_[0].site);
                                                cancelToken_.cancel(); // cancel alt download
                                                break;
                                            }
                                        }
                                        catch (const std::exception &e)
                                        {
                                            spdlog::debug("[Group:{}] Primary watcher checkStatus error: {}",
                                                          groupName_, e.what());
                                        }
                                    }
                                    spdlog::debug("[Group:{}] Primary-source watcher exiting",
                                                  groupName_);
                                });
                        }

                        // Download from this pairing (blocks until stream ends or cancel)
                        downloadFrom(pairing, config, prefetchedUrl);

                        // Stop primary watcher
                        if (primaryWatcher)
                        {
                            primaryWatcher->request_stop();
                            primaryWatcher->join();
                            primaryWatcher.reset();
                        }

                        {
                            std::lock_guard lock(stateMutex_);
                            state_.recording = false;
                        }
                        emitStateChange();

                        // ── Mobile→PC transition ────────────────────────
                        // After download ends, re-check mobile status. If the
                        // stream started as mobile but is now PC (landscape),
                        // cancel all parallel recorders — we only need the
                        // primary. The primary stays as favorite (index 0).
                        if (startedAsMobile && !parallelThreads.empty())
                        {
                            bool nowMobile = false;
                            try
                            {
                                nowMobile = pairing.plugin->isMobile();
                            }
                            catch (...)
                            {
                            }

                            if (!nowMobile)
                            {
                                spdlog::info("[Group:{}] {} [{}] switched from MOBILE to PC — "
                                             "cancelling {} parallel recorder(s), keeping primary",
                                             groupName_, pairing.username, pairing.site,
                                             parallelThreads.size());
                                for (auto &t : parallelTokens)
                                    t->cancel();
                            }
                        }

                        // Wait for parallel downloads to finish.
                        // If group is being stopped, cancel the parallel tokens first.
                        if (!parallelThreads.empty())
                        {
                            if (!running_.load() || quitting_.load())
                            {
                                for (auto &t : parallelTokens)
                                    t->cancel();
                            }
                            spdlog::info("[Group:{}] Waiting for {} parallel download(s) to finish",
                                         groupName_, parallelThreads.size());
                            parallelThreads.clear(); // join all
                            parallelTokens.clear();
                        }

                        // Brief pause after download, then continue cycling
                        sleepInterruptible(sleepAfterDownload_.load());
                        break; // restart cycle from pairing[0]
                    }

                    // ── NOTEXIST / DELETED → skip this pairing ──────────
                    if (status == Status::NotExist || status == Status::Deleted)
                    {
                        spdlog::warn("[Group:{}] {} [{}] does not exist, skipping in cycle",
                                     groupName_, pairing.username, pairing.site);
                        continue;
                    }

                    // ── RATELIMIT → tiny pause then continue ────────────
                    if (status == Status::RateLimit || status == Status::Cloudflare)
                    {
                        sleepInterruptible(2); // brief backoff, then next pairing
                        continue;
                    }

                    // ── OFFLINE / PRIVATE / anything else → next pairing immediately
                    // No delay! That's the whole point.
                }

                // ── All pairings checked, none were live ────────────────
                if (!anyLive && running_.load() && !quitting_.load())
                {
                    {
                        std::lock_guard lock(stateMutex_);
                        state_.activePairingIdx = -1;
                        state_.activeStatus = Status::Offline;
                    }
                    emitStateChange();

                    const int offlineSleep = sleepAllOffline_.load();
                    spdlog::debug("[Group:{}] All pairings offline, sleeping {}s",
                                  groupName_, offlineSleep);
                    sleepInterruptible(offlineSleep);
                }
            }

            // Cleanup
            {
                std::lock_guard lock(stateMutex_);
                state_.running = false;
                state_.recording = false;
                state_.activeStatus = Status::NotRunning;
                state_.activePairingIdx = -1;
            }
            emitStateChange();

            spdlog::info("[Group:{}] Cycling thread exiting", groupName_);
        }
        catch (const std::exception &e)
        {
            spdlog::error("[Group:{}] FATAL thread exception: {}", groupName_, e.what());
        }
        catch (...)
        {
            spdlog::error("[Group:{}] FATAL unknown thread exception", groupName_);
        }

        // Ensure state is cleaned up even after exception
        {
            std::lock_guard lock(stateMutex_);
            state_.running = false;
            state_.recording = false;
            state_.activeStatus = Status::NotRunning;
            state_.activePairingIdx = -1;
        }
        running_.store(false);
    }

    // ─────────────────────────────────────────────────────────────────
    // Probe a pairing's stream to determine if it's mobile (portrait).
    // Calls getVideoUrl() which internally parses the master m3u8 and
    // stores RESOLUTION= portrait flag on the plugin.  The video URL
    // is stored in videoUrlOut for later download (avoids double fetch).
    // Returns true if the probe succeeded (even if not mobile).
    // ─────────────────────────────────────────────────────────────────
    bool ModelGroup::probeStreamMobile(GroupPairing &pairing, std::string &videoUrlOut)
    {
        try
        {
            videoUrlOut = pairing.plugin->getVideoUrl();
        }
        catch (const std::exception &e)
        {
            spdlog::error("[Group:{}] {} [{}] probeStreamMobile getVideoUrl failed: {}",
                          groupName_, pairing.username, pairing.site, e.what());
            videoUrlOut.clear();
            return false;
        }
        if (videoUrlOut.empty())
            return false;

        // lastMasterPortrait() is now set by getVideoUrl()'s internal
        // selectResolution() / master playlist parsing.
        bool portrait = pairing.plugin->lastMasterPortrait();
        spdlog::debug("[Group:{}] {} [{}] stream probe: portrait={} (url={}...)",
                      groupName_, pairing.username, pairing.site, portrait,
                      videoUrlOut.substr(0, std::min<size_t>(60, videoUrlOut.size())));
        return true;
    }

    // ─────────────────────────────────────────────────────────────────
    // Download from a specific pairing
    // ─────────────────────────────────────────────────────────────────
    bool ModelGroup::downloadFrom(GroupPairing &pairing, const AppConfig &config,
                                  const std::string &prefetchedUrl)
    {
        cancelToken_.reset();
        return downloadFromWithToken(pairing, config, cancelToken_, prefetchedUrl);
    }

    bool ModelGroup::downloadFromWithToken(GroupPairing &pairing, const AppConfig &config,
                                           CancellationToken &token,
                                           const std::string &prefetchedUrl)
    {
        // Get video URL — use pre-fetched if available (from probeStreamMobile)
        std::string videoUrl = prefetchedUrl;
        if (videoUrl.empty())
        {
            try
            {
                videoUrl = pairing.plugin->getVideoUrl();
            }
            catch (const std::exception &e)
            {
                spdlog::error("[Group:{}] {} [{}] getVideoUrl failed: {}",
                              groupName_, pairing.username, pairing.site, e.what());
                return false;
            }
        }

        if (videoUrl.empty())
        {
            spdlog::warn("[Group:{}] {} [{}] empty video URL",
                         groupName_, pairing.username, pairing.site);
            return false;
        }

        // Generate output path: downloads/<username> [<slug>]/<number>.<ext>
        std::string slug = SiteRegistry::instance().nameToSlug(pairing.site);
        if (slug.empty())
            slug = pairing.site;

        // Helper: generate next output path for a given base dir
        auto generateNextPath = [&](bool mobile) -> std::string
        {
            auto baseDir = config.downloadsDir /
                           buildFolderName(config.folderFormat, pairing.username, slug);
            if (mobile)
                baseDir /= "Mobile";
            std::filesystem::create_directories(baseDir);

            const auto &fmt2 = getFormatInfo(config.container);
            int num = 1;
            std::error_code ec2;
            for (const auto &entry : std::filesystem::directory_iterator(baseDir, ec2))
            {
                if (!entry.is_regular_file())
                    continue;
                auto name = entry.path().stem().string();
                try
                {
                    int n = std::stoi(name);
                    if (n >= num)
                        num = n + 1;
                }
                catch (...)
                {
                }
            }
            return (baseDir / (std::to_string(num) + fmt2.extension)).string();
        };

        // Start ALL recordings in the non-mobile (PC) folder.
        // The API's isMobile flag tells us the broadcaster's DEVICE,
        // not the stream orientation — ALL sites report the same flag.
        // The resolution change callback will detect portrait (h > w)
        // on the first packet and move the mobile view to Mobile/.
        // VR sites also always start here (VR is never mobile).
        std::string outputPath = generateNextPath(false);
        pairing.plugin->setMobile(false);
        spdlog::info("[Group:{}] Recording {} [{}] to: {}",
                     groupName_, pairing.username, pairing.site, outputPath);

        // Record using HLS recorder
        HLSRecorder recorder(config);

        // Fresh master for orientation (mobile ↔ PC) checks — all sites;
        // the only source for single-use masters (CB).
        {
            auto *plugin = pairing.plugin.get();
            recorder.setMasterUrlProvider([plugin]() -> std::string
                                          {
                std::lock_guard lock(plugin->recorderApiMutex());
                return plugin->freshMasterUrl(); },
                                          plugin->masterUrlIsSingleUse());
        }

        // Resolution change callback — when stream resolution changes
        // (model switched mobile↔desktop), close current file and start
        // a new one in the appropriate folder.
        // VR sites are NEVER mobile — ignore portrait detection for them.
        recorder.setResolutionChangeCallback([&](const ResolutionInfo &ri) -> std::string
                                             {
            bool mobile = ri.isMobile && !isVrSlug(pairing.site);
            spdlog::info("[Group:{}] Resolution {}: {}x{} (mobile={}, via {})",
                         groupName_,
                         ri.source == ResolutionInfo::Source::MasterPlaylist
                             ? "from master playlist" : "change",
                         ri.width, ri.height, mobile,
                         ri.source == ResolutionInfo::Source::MasterPlaylist
                             ? "master-playlist" : "codec-params");
            // Keeps the Mobile→PC transition check after the download honest
            pairing.plugin->setMobile(mobile);
            return generateNextPath(mobile); });

        // Pass masterUrl for SegmentFeeder orientation monitoring
        std::string mUrl = pairing.plugin->masterUrl();
        auto result = recorder.record(videoUrl, outputPath, token,
                                      config.userAgent, "", {}, {}, mUrl);

        // Post-recording validation. The recorder may have switched between
        // desktop and Mobile output files after an orientation change.
        if (result.outputFiles.empty())
            result.outputFiles.push_back(outputPath);

        bool hasValidOutput = false;
        for (const auto &recordedFile : result.outputFiles)
        {
            std::error_code ec;
            if (!std::filesystem::exists(recordedFile, ec))
                continue;

            auto fileSize = std::filesystem::file_size(recordedFile, ec);
            if (fileSize == 0)
            {
                std::filesystem::remove(recordedFile, ec);
                spdlog::warn("[Group:{}] Removed zero-byte output", groupName_);
                continue;
            }
            hasValidOutput = true;
            spdlog::info("[Group:{}] Recording complete: {} ({} bytes)",
                         groupName_, recordedFile, fileSize);
        }

        return result.success && hasValidOutput;
    }

    // ─────────────────────────────────────────────────────────────────
    // Interruptible sleep
    // ─────────────────────────────────────────────────────────────────
    void ModelGroup::sleepInterruptible(int seconds)
    {
        std::unique_lock lock(sleepMutex_);
        sleepCv_.wait_for(lock, std::chrono::seconds(seconds),
                          [this]
                          { return !running_.load() || quitting_.load(); });
    }

} // namespace sm

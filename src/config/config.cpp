#include "config/config.h"
#include "core/site_plugin.h"
#include <spdlog/spdlog.h>
#include <algorithm>
#include <cctype>
#include <fstream>
#include <cstdlib>

namespace sm
{
    namespace
    {
        std::string canonicalSiteId(const std::string &site)
        {
            std::string lowered = site;
            std::transform(lowered.begin(), lowered.end(), lowered.begin(),
                           [](unsigned char c)
                           { return static_cast<char>(std::tolower(c)); });

            const auto &registry = SiteRegistry::instance();
            for (const auto &siteName : registry.siteNames())
            {
                std::string loweredName = siteName;
                std::transform(loweredName.begin(), loweredName.end(), loweredName.begin(),
                               [](unsigned char c)
                               { return static_cast<char>(std::tolower(c)); });

                std::string slug = registry.nameToSlug(siteName);
                std::string loweredSlug = slug;
                std::transform(loweredSlug.begin(), loweredSlug.end(), loweredSlug.begin(),
                               [](unsigned char c)
                               { return static_cast<char>(std::tolower(c)); });

                if (lowered == loweredName || lowered == loweredSlug)
                    return loweredSlug;
            }
            return lowered;
        }

        bool siteMatches(const std::string &storedSite, const std::string &requestedSite)
        {
            return requestedSite.empty() ||
                   canonicalSiteId(storedSite) == canonicalSiteId(requestedSite);
        }
    }

    // ─────────────────────────────────────────────────────────────────
    // JSON serialization for ModelConfig
    // ─────────────────────────────────────────────────────────────────
    void to_json(nlohmann::json &j, const ModelConfig &m)
    {
        j = nlohmann::json{
            {"site", m.site},
            {"username", m.username},
            {"running", m.running},
            {"status", statusToString(m.lastStatus)},
            {"recording", m.recording}};
        if (m.gender != Gender::Unknown)
            j["gender"] = static_cast<int>(m.gender);
        if (!m.country.empty())
            j["country"] = m.country;
        if (!m.crossRegisterGroup.empty())
            j["crossRegisterGroup"] = m.crossRegisterGroup;
        if (m.useProxy)
            j["useProxy"] = true;
        // VR config (only persist if it's a VR model)
        if (m.vrConfig.isVR())
        {
            j["vr"] = {
                {"projection", vrProjectionToString(m.vrConfig.projection)},
                {"stereoMode", vrStereoModeToString(m.vrConfig.stereoMode)},
                {"fov", m.vrConfig.fov},
                {"embedMetadata", m.vrConfig.embedMetadata}};
            if (!m.vrConfig.customTags.empty())
                j["vr"]["customTags"] = m.vrConfig.customTags;
        }
    }

    static Status parseStatusString(const std::string &s)
    {
        if (s == "PUBLIC")
            return Status::Public;
        if (s == "PRIVATE")
            return Status::Private;
        if (s == "OFFLINE")
            return Status::Offline;
        if (s == "ONLINE")
            return Status::Online;
        if (s == "ERROR")
            return Status::Error;
        if (s == "CONNECTION_ERROR" || s == "CONNECTIONERROR")
            return Status::ConnectionError;
        if (s == "RATELIMIT")
            return Status::RateLimit;
        if (s == "NOTEXIST")
            return Status::NotExist;
        if (s == "DELETED")
            return Status::Deleted;
        if (s == "RESTRICTED")
            return Status::Restricted;
        if (s == "CLOUDFLARE")
            return Status::Cloudflare;
        if (s == "LONG_OFFLINE")
            return Status::LongOffline;
        if (s == "PAUSED" || s == "Paused" || s == "NOT_RUNNING" || s == "Not Running")
            return Status::NotRunning;
        return Status::Unknown;
    }

    void from_json(const nlohmann::json &j, ModelConfig &m)
    {
        j.at("site").get_to(m.site);
        j.at("username").get_to(m.username);
        m.running = j.value("running", true);
        m.recording = j.value("recording", false);
        m.lastStatus = parseStatusString(j.value("status", "OFFLINE"));
        if (j.contains("gender"))
            m.gender = static_cast<Gender>(j["gender"].get<int>());
        if (j.contains("country"))
            j.at("country").get_to(m.country);
        if (j.contains("crossRegisterGroup"))
            j.at("crossRegisterGroup").get_to(m.crossRegisterGroup);
        m.useProxy = j.value("useProxy", false);
        // VR config
        if (j.contains("vr") && j["vr"].is_object())
        {
            auto &vr = j["vr"];
            m.vrConfig.projection = parseVRProjection(vr.value("projection", "none"));
            m.vrConfig.stereoMode = parseVRStereoMode(vr.value("stereoMode", "mono"));
            m.vrConfig.fov = vr.value("fov", 180);
            m.vrConfig.embedMetadata = vr.value("embedMetadata", true);
            if (vr.contains("customTags") && vr["customTags"].is_object())
            {
                m.vrConfig.customTags = vr["customTags"].get<std::map<std::string, std::string>>();
            }
        }
    }

    // ─────────────────────────────────────────────────────────────────
    // ModelConfigStore
    // ─────────────────────────────────────────────────────────────────
    void ModelConfigStore::load(const std::filesystem::path &path)
    {
        std::lock_guard lock(mutex_);
        lastPath_ = path;
        models_.clear();

        if (!std::filesystem::exists(path))
        {
            spdlog::info("Config file not found, starting fresh: {}", path.string());
            return;
        }

        // Skip empty files (e.g. first boot with Docker volume)
        {
            std::error_code ec;
            if (std::filesystem::file_size(path, ec) == 0 && !ec)
            {
                spdlog::info("Config file is empty, starting fresh: {}", path.string());
                return;
            }
        }

        // Try loading from the primary config file
        if (tryLoadFrom_(path))
        {
            spdlog::info("Loaded {} models from config", models_.size());
            return;
        }

        // Primary config is corrupt — try the backup
        auto bakPath = path;
        bakPath += ".bak";
        if (std::filesystem::exists(bakPath))
        {
            spdlog::warn("Primary config corrupt, trying backup: {}", bakPath.string());
            if (tryLoadFrom_(bakPath))
            {
                spdlog::info("Recovered {} models from backup config", models_.size());
                // Restore the backup over the corrupt primary
                std::error_code ec;
                std::filesystem::copy_file(bakPath, path,
                                           std::filesystem::copy_options::overwrite_existing, ec);
                if (!ec)
                    spdlog::info("Restored backup config over corrupt primary");
                return;
            }
        }

        spdlog::error("Failed to load config from primary and backup — starting fresh");
    }

    bool ModelConfigStore::tryLoadFrom_(const std::filesystem::path &path)
    {
        try
        {
            std::ifstream f(path);
            if (!f.is_open())
                return false;

            auto j = nlohmann::json::parse(f);
            if (!j.is_array())
            {
                spdlog::warn("Config is not a JSON array: {}", path.string());
                return false;
            }

            auto loaded = j.get<std::vector<ModelConfig>>();
            // Treat an empty array from a file that clearly should have data
            // as potentially corrupt only if the file is suspiciously small
            // (e.g. just "[]"). A genuinely empty config is valid for first launch.
            if (loaded.empty())
            {
                auto fileSize = std::filesystem::file_size(path);
                if (fileSize < 10)
                {
                    spdlog::warn("Config file appears truncated ({} bytes): {}",
                                 fileSize, path.string());
                    // Still valid JSON, but suspicious — try backup
                    return false;
                }
            }

            models_ = std::move(loaded);
            return true;
        }
        catch (const std::exception &e)
        {
            spdlog::error("Failed to parse config {}: {}", path.string(), e.what());
            return false;
        }
    }

    void ModelConfigStore::save(const std::filesystem::path &path) const
    {
        std::lock_guard lock(mutex_);
        try
        {
            nlohmann::json j = models_;
            std::string data = j.dump(2);

            // Validate serialized data before writing (sanity check)
            if (data.empty() || data == "null")
            {
                spdlog::error("Refusing to save empty/null config — data corruption avoided");
                return;
            }

            // Atomic save: write to temp file, then rename over the original.
            // If we crash mid-write, only the .tmp is corrupted — original is safe.
            auto tmpPath = path;
            tmpPath += ".tmp";
            auto bakPath = path;
            bakPath += ".bak";

            // Step 1: Write to .tmp
            {
                std::ofstream f(tmpPath, std::ios::trunc);
                if (!f.is_open())
                {
                    spdlog::error("Failed to open temp config for writing: {}", tmpPath.string());
                    return;
                }
                f << data;
                f.flush();
                if (!f.good())
                {
                    spdlog::error("Failed to write temp config: {}", tmpPath.string());
                    return;
                }
            }

            // Step 2: Verify the .tmp file is valid JSON before committing
            try
            {
                std::ifstream verify(tmpPath);
                auto verifyJson = nlohmann::json::parse(verify);
                if (!verifyJson.is_array())
                {
                    spdlog::error("Temp config verification failed — not a JSON array");
                    std::filesystem::remove(tmpPath);
                    return;
                }
            }
            catch (const std::exception &e)
            {
                spdlog::error("Temp config verification failed: {}", e.what());
                std::filesystem::remove(tmpPath);
                return;
            }

            // Step 3: Backup existing file (rotate .bak)
            if (std::filesystem::exists(path))
            {
                std::error_code ec;
                std::filesystem::copy_file(path, bakPath,
                                           std::filesystem::copy_options::overwrite_existing, ec);
                if (ec)
                    spdlog::warn("Failed to create config backup: {}", ec.message());
            }

            // Step 4: Atomic rename .tmp → config.json
            std::error_code ec;
            std::filesystem::rename(tmpPath, path, ec);
            if (ec)
            {
                spdlog::error("Failed to rename temp config: {}", ec.message());
                // Fallback: direct copy
                std::filesystem::copy_file(tmpPath, path,
                                           std::filesystem::copy_options::overwrite_existing, ec);
                std::filesystem::remove(tmpPath);
            }

            spdlog::debug("Saved {} models to config (atomic)", models_.size());
        }
        catch (const std::exception &e)
        {
            spdlog::error("Failed to save config: {}", e.what());
        }
    }

    void ModelConfigStore::save() const
    {
        if (!lastPath_.empty())
            save(lastPath_);
    }

    void ModelConfigStore::add(const ModelConfig &model)
    {
        std::lock_guard lock(mutex_);
        // Check for duplicate
        for (const auto &m : models_)
        {
            if (m.username == model.username && siteMatches(m.site, model.site))
                return;
        }
        models_.push_back(model);
        spdlog::info("Added model: {} [{}]", model.username, model.site);
    }

    bool ModelConfigStore::remove(const std::string &username, const std::string &siteslug)
    {
        std::lock_guard lock(mutex_);
        auto it = std::remove_if(models_.begin(), models_.end(),
                                 [&](const ModelConfig &m)
                                 {
                                     if (siteslug.empty())
                                         return m.username == username;
                                     return m.username == username &&
                                            siteMatches(m.site, siteslug);
                                 });
        if (it != models_.end())
        {
            models_.erase(it, models_.end());
            return true;
        }
        return false;
    }

    bool ModelConfigStore::updateStatus(const std::string &username, const std::string &siteslug,
                                        Status status, bool recording)
    {
        std::lock_guard lock(mutex_);
        bool updated = false;
        for (auto &m : models_)
        {
            if (m.username == username && siteMatches(m.site, siteslug))
            {
                m.lastStatus = status;
                m.recording = recording;
                updated = true;
            }
        }
        return updated;
    }

    bool ModelConfigStore::updateRunning(const std::string &username, const std::string &siteslug,
                                         bool running)
    {
        std::lock_guard lock(mutex_);
        bool updated = false;
        for (auto &m : models_)
        {
            if (m.username == username && siteMatches(m.site, siteslug))
            {
                m.running = running;
                updated = true;
            }
        }
        return updated;
    }

    std::vector<ModelConfig> ModelConfigStore::getAll() const
    {
        std::lock_guard lock(mutex_);
        return models_;
    }

    bool ModelConfigStore::setCrossRegisterGroup(const std::string &username, const std::string &site,
                                                 const std::string &groupName)
    {
        std::lock_guard lock(mutex_);
        bool updated = false;
        for (auto &m : models_)
        {
            if (m.username == username && siteMatches(m.site, site))
            {
                m.crossRegisterGroup = groupName;
                updated = true;
            }
        }
        return updated;
    }

    void ModelConfigStore::setUseProxy(const std::string &username, const std::string &site, bool useProxy)
    {
        std::lock_guard lock(mutex_);
        for (auto &m : models_)
        {
            if (m.username == username && siteMatches(m.site, site))
                m.useProxy = useProxy;
        }
    }

    std::optional<ModelConfig> ModelConfigStore::find(const std::string &username,
                                                      const std::string &siteslug) const
    {
        std::lock_guard lock(mutex_);
        for (const auto &m : models_)
        {
            if (m.username == username && siteMatches(m.site, siteslug))
                return m;
        }
        return std::nullopt;
    }

    size_t ModelConfigStore::count() const
    {
        std::lock_guard lock(mutex_);
        return models_.size();
    }

    // ─────────────────────────────────────────────────────────────────
    // AppConfig
    // ─────────────────────────────────────────────────────────────────
    static std::string getEnv(const char *name, const std::string &defaultVal = "")
    {
        const char *val = std::getenv(name);
        return val ? std::string(val) : defaultVal;
    }

    static int getEnvInt(const char *name, int defaultVal)
    {
        const char *val = std::getenv(name);
        if (!val)
            return defaultVal;
        try
        {
            return std::stoi(val);
        }
        catch (...)
        {
            return defaultVal;
        }
    }

    static float getEnvFloat(const char *name, float defaultVal)
    {
        const char *val = std::getenv(name);
        if (!val)
            return defaultVal;
        try
        {
            return std::stof(val);
        }
        catch (...)
        {
            return defaultVal;
        }
    }

    static bool getEnvBool(const char *name, bool defaultVal)
    {
        const char *val = std::getenv(name);
        if (!val)
            return defaultVal;
        std::string s(val);
        return s == "1" || s == "true" || s == "True" || s == "yes";
    }

    void AppConfig::loadFromEnv()
    {
        configDir = getEnv("STRMNTR_CONFIG_DIR", configDir.string());
        downloadsDir = getEnv("STRMNTR_DOWNLOAD_DIR", downloadsDir.string());
        container = parseContainerFormat(getEnv("STRMNTR_CONTAINER", "mkv"));
        wantedResolution = getEnvInt("STRMNTR_RESOLUTION", wantedResolution);
        ffmpegReadRate = getEnvBool("STRMNTR_FFMPEG_READRATE", ffmpegReadRate);
        ffmpegPath = getEnv("STRMNTR_FFMPEG_PATH", ffmpegPath.string());
        n_m3u8dlPath = getEnv("STRMNTR_N_M3U8DL_PATH", n_m3u8dlPath.string());
        userAgent = getEnv("STRMNTR_USER_AGENT", userAgent);
        verifySsl = getEnvBool("STRMNTR_VERIFY_SSL", verifySsl);
        webHost = getEnv("STRMNTR_HOST", webHost);
        webPort = getEnvInt("STRMNTR_PORT", webPort);
        webUsername = getEnv("STRMNTR_USERNAME", webUsername);
        webPassword = getEnv("STRMNTR_PASSWORD", webPassword);
        webEnabled = getEnvBool("STRMNTR_WEB_ENABLED", webEnabled);
        minFreeDiskPercent = getEnvFloat("STRMNTR_MIN_FREE_SPACE", minFreeDiskPercent);
        debug = getEnvBool("STRMNTR_DEBUG", debug);

        // Proxy from env (single proxy for backward compatibility)
        std::string envProxy = getEnv("STRMNTR_PROXY", "");
        if (!envProxy.empty())
        {
            proxyEnabled = true;
            ProxyEntry entry;
            entry.url = envProxy;
            // Auto-detect type from URL scheme
            if (envProxy.find("socks5h://") == 0)
                entry.type = ProxyType::SOCKS5H;
            else if (envProxy.find("socks5://") == 0)
                entry.type = ProxyType::SOCKS5;
            else if (envProxy.find("socks4a://") == 0)
                entry.type = ProxyType::SOCKS4A;
            else if (envProxy.find("socks4://") == 0)
                entry.type = ProxyType::SOCKS4;
            else if (envProxy.find("https://") == 0)
                entry.type = ProxyType::HTTPS;
            else
                entry.type = ProxyType::HTTP;
            proxies.clear();
            proxies.push_back(entry);
        }

        int segTime = getEnvInt("STRMNTR_SEGMENT_TIME", 0);
        segmentTimeSec = segTime > 0 ? segTime : 0;

        std::string resPref = getEnv("STRMNTR_RESOLUTION_PREF", "closest");
        if (resPref == "exact")
            resolutionPref = ResolutionPref::Exact;
        else if (resPref == "exact_or_least_higher")
            resolutionPref = ResolutionPref::ExactOrLeastHigher;
        else if (resPref == "exact_or_highest_lower")
            resolutionPref = ResolutionPref::ExactOrHighestLower;
        else
            resolutionPref = ResolutionPref::Closest;

        // Encoding config from environment
        std::string encType = getEnv("STRMNTR_ENCODER", "");
        if (!encType.empty())
            encoding.encoder = parseEncoderType(encType);
        encoding.enableCuda = getEnvBool("STRMNTR_CUDA", encoding.enableCuda);
        encoding.crf = getEnvInt("STRMNTR_CRF", encoding.crf);
        encoding.preset = getEnv("STRMNTR_PRESET", encoding.preset);
        encoding.copyAudio = getEnvBool("STRMNTR_COPY_AUDIO", encoding.copyAudio);
        encoding.audioBitrate = getEnvInt("STRMNTR_AUDIO_BITRATE", encoding.audioBitrate);
        encoding.threads = getEnvInt("STRMNTR_ENCODER_THREADS", encoding.threads);
    }

    void AppConfig::loadFromFile(const std::filesystem::path &path)
    {
        if (!std::filesystem::exists(path))
            return;
        // Skip empty files (e.g. first boot with Docker volume)
        if (std::filesystem::file_size(path) == 0)
            return;
        try
        {
            std::ifstream f(path);
            auto j = nlohmann::json::parse(f);
            if (j.contains("downloads_dir"))
                downloadsDir = j["downloads_dir"].get<std::string>();
            if (j.contains("container"))
                container = parseContainerFormat(j["container"]);
            if (j.contains("resolution"))
                wantedResolution = j["resolution"];
            if (j.contains("ffmpeg_path"))
                ffmpegPath = j["ffmpeg_path"].get<std::string>();
            if (j.contains("n_m3u8dl_path"))
                n_m3u8dlPath = j["n_m3u8dl_path"].get<std::string>();
            if (j.contains("user_agent"))
                userAgent = j["user_agent"];
            if (j.contains("verify_ssl"))
                verifySsl = j["verify_ssl"];
            if (j.contains("minimize_to_tray"))
                minimizeToTray = j["minimize_to_tray"];
            if (j.contains("auto_start_on_login"))
                autoStartOnLogin = j["auto_start_on_login"];
            if (j.contains("incognito_mode"))
                incognitoMode = j["incognito_mode"];
            if (j.contains("debug"))
                debug = j["debug"];
            if (j.contains("log_level"))
                logLevel = j["log_level"].get<std::string>();
            if (j.contains("auto_remove_non_existent"))
                autoRemoveNonExistent = j["auto_remove_non_existent"];
            if (j.contains("spy_private_enabled"))
                spyPrivateEnabled = j["spy_private_enabled"];
            if (j.contains("stripchat_cookies"))
                stripchatCookies = j["stripchat_cookies"].get<std::string>();
            if (j.contains("segment_time"))
                segmentTimeSec = j["segment_time"];
            if (j.contains("filename_format"))
                filenameFormat = j["filename_format"].get<std::string>();
            if (j.contains("folder_format"))
                folderFormat = j["folder_format"].get<std::string>();
            if (j.contains("recording_mode"))
                recordingMode = std::clamp(j["recording_mode"].get<int>(), 0, 2);
            if (j.contains("chunk_size_mb"))
                chunkSizeMB = std::clamp(j["chunk_size_mb"].get<int>(), 50, 10000);
            if (j.contains("chunk_duration_min"))
                chunkDurationMin = std::clamp(j["chunk_duration_min"].get<int>(), 1, 1440);
            if (j.contains("web_host"))
                webHost = j["web_host"];
            if (j.contains("web_port"))
                webPort = j["web_port"];
            if (j.contains("web_username"))
                webUsername = j["web_username"];
            if (j.contains("web_password"))
                webPassword = j["web_password"];
            if (j.contains("web_enabled"))
                webEnabled = j["web_enabled"];
            if (j.contains("web_static_dir"))
                webStaticDir = j["web_static_dir"].get<std::string>();
            if (j.contains("enable_preview_capture"))
                enablePreviewCapture = j["enable_preview_capture"];
            if (j.contains("thumbnail_enabled"))
                thumbnailEnabled = j["thumbnail_enabled"];
            if (j.contains("thumbnail_width"))
                thumbnailWidth = j["thumbnail_width"];
            if (j.contains("thumbnail_columns"))
                thumbnailColumns = j["thumbnail_columns"];
            if (j.contains("thumbnail_rows"))
                thumbnailRows = j["thumbnail_rows"];

            // Per-site options
            if (j.contains("site_options") && j["site_options"].is_object())
            {
                for (auto &[slug, soj] : j["site_options"].items())
                {
                    SiteOptions so;
                    so.enabled = soj.value("enabled", true);
                    so.quality = soj.value("quality", 0);
                    siteOptions[slug] = so;
                }
            }

            // Proxy config — new array format with backward compatibility
            if (j.contains("proxy_enabled"))
                proxyEnabled = j["proxy_enabled"];
            if (j.contains("proxy_max_failures"))
                proxyMaxFailures = j["proxy_max_failures"];
            if (j.contains("proxy_disable_sec"))
                proxyDisableSec = j["proxy_disable_sec"];
            if (j.contains("proxy_auto_disable"))
                proxyAutoDisable = j["proxy_auto_disable"];
            if (j.contains("vpn_enabled"))
                vpnEnabled = j["vpn_enabled"];

            proxies.clear();
            if (j.contains("proxies") && j["proxies"].is_array())
            {
                // New format: array of proxy objects
                for (const auto &pj : j["proxies"])
                {
                    ProxyEntry entry;
                    entry.url = pj.value("url", "");
                    entry.type = parseProxyType(pj.value("type", "http"));
                    entry.rolling = pj.value("rolling", false);
                    entry.enabled = pj.value("enabled", true);
                    entry.name = pj.value("name", "");
                    if (!entry.url.empty())
                        proxies.push_back(entry);
                }
            }
            else if (j.contains("proxy_url") && !j["proxy_url"].get<std::string>().empty())
            {
                // Legacy single proxy format — convert to array
                ProxyEntry entry;
                entry.url = j["proxy_url"].get<std::string>();
                if (j.contains("proxy_type"))
                {
                    entry.type = parseProxyType(j["proxy_type"].get<std::string>());
                }
                else
                {
                    // Auto-detect type from URL scheme (Issue #3 — same logic as env-var path)
                    if (entry.url.find("socks5h://") == 0)
                        entry.type = ProxyType::SOCKS5H;
                    else if (entry.url.find("socks5://") == 0)
                        entry.type = ProxyType::SOCKS5;
                    else if (entry.url.find("socks4a://") == 0)
                        entry.type = ProxyType::SOCKS4A;
                    else if (entry.url.find("socks4://") == 0)
                        entry.type = ProxyType::SOCKS4;
                    else if (entry.url.find("https://") == 0)
                        entry.type = ProxyType::HTTPS;
                    else
                        entry.type = ProxyType::HTTP;
                }
                proxies.push_back(entry);
            }

            // Encoding config
            if (j.contains("encoding") && j["encoding"].is_object())
            {
                auto &enc = j["encoding"];
                if (enc.contains("encoder"))
                    encoding.encoder = parseEncoderType(enc["encoder"].get<std::string>());
                encoding.enableCuda = enc.value("enable_cuda", encoding.enableCuda);
                encoding.crf = enc.value("crf", encoding.crf);
                encoding.preset = enc.value("preset", encoding.preset);
                encoding.copyAudio = enc.value("copy_audio", encoding.copyAudio);
                encoding.audioBitrate = enc.value("audio_bitrate", encoding.audioBitrate);
                encoding.maxWidth = enc.value("max_width", encoding.maxWidth);
                encoding.maxHeight = enc.value("max_height", encoding.maxHeight);
                encoding.threads = enc.value("threads", encoding.threads);
            }

            // Per-site VR defaults
            if (j.contains("site_vr_defaults") && j["site_vr_defaults"].is_object())
            {
                for (auto &[slug, vrj] : j["site_vr_defaults"].items())
                {
                    VRConfig vr;
                    vr.projection = parseVRProjection(vrj.value("projection", "none"));
                    vr.stereoMode = parseVRStereoMode(vrj.value("stereoMode", "mono"));
                    vr.fov = vrj.value("fov", 180);
                    vr.embedMetadata = vrj.value("embedMetadata", true);
                    if (vrj.contains("customTags") && vrj["customTags"].is_object())
                    {
                        vr.customTags = vrj["customTags"].get<std::map<std::string, std::string>>();
                    }
                    siteVRDefaults[slug] = vr;
                }
            }
            else
            {
                // Set sensible defaults for known VR sites
                VRConfig scvrDefault;
                scvrDefault.projection = VRProjection::Fisheye180;
                scvrDefault.stereoMode = VRStereoMode::SideBySide;
                scvrDefault.fov = 180;
                siteVRDefaults["SCVR"] = scvrDefault;

                VRConfig dcvrDefault;
                dcvrDefault.projection = VRProjection::Fisheye180;
                dcvrDefault.stereoMode = VRStereoMode::SideBySide;
                dcvrDefault.fov = 180;
                siteVRDefaults["DCVR"] = dcvrDefault;
            }
        }
        catch (const std::exception &e)
        {
            spdlog::error("Failed to load app config: {}", e.what());
        }
    }

    void AppConfig::saveToFile(const std::filesystem::path &path) const
    {
        nlohmann::json j;
        j["downloads_dir"] = downloadsDir.string();
        j["container"] = (container == ContainerFormat::MP4) ? "mp4" : (container == ContainerFormat::TS) ? "ts"
                                                                                                          : "mkv";
        j["resolution"] = wantedResolution;
        j["ffmpeg_path"] = ffmpegPath.string();
        j["n_m3u8dl_path"] = n_m3u8dlPath.string();
        j["user_agent"] = userAgent;
        j["verify_ssl"] = verifySsl;
        j["minimize_to_tray"] = minimizeToTray;
        j["auto_start_on_login"] = autoStartOnLogin;
        j["incognito_mode"] = incognitoMode;
        j["debug"] = debug;
        j["log_level"] = logLevel;
        j["auto_remove_non_existent"] = autoRemoveNonExistent;
        j["spy_private_enabled"] = spyPrivateEnabled;
        if (!stripchatCookies.empty())
            j["stripchat_cookies"] = stripchatCookies;
        j["segment_time"] = segmentTimeSec;
        j["filename_format"] = filenameFormat;
        j["folder_format"] = folderFormat;
        j["recording_mode"] = recordingMode;
        j["chunk_size_mb"] = chunkSizeMB;
        j["chunk_duration_min"] = chunkDurationMin;
        j["web_host"] = webHost;
        j["web_port"] = webPort;
        j["web_username"] = webUsername;
        j["web_password"] = webPassword;
        j["web_enabled"] = webEnabled;
        j["web_static_dir"] = webStaticDir;
        j["enable_preview_capture"] = enablePreviewCapture;
        j["thumbnail_enabled"] = thumbnailEnabled;
        j["thumbnail_width"] = thumbnailWidth;
        j["thumbnail_columns"] = thumbnailColumns;
        j["thumbnail_rows"] = thumbnailRows;

        // Per-site options
        nlohmann::json soJson;
        for (const auto &[slug, so] : siteOptions)
        {
            soJson[slug] = {
                {"enabled", so.enabled},
                {"quality", so.quality}};
        }
        j["site_options"] = soJson;

        // Proxy config — new array format
        j["proxy_enabled"] = proxyEnabled;
        j["proxy_max_failures"] = proxyMaxFailures;
        j["proxy_disable_sec"] = proxyDisableSec;
        j["proxy_auto_disable"] = proxyAutoDisable;
        j["vpn_enabled"] = vpnEnabled;

        nlohmann::json proxyArr = nlohmann::json::array();
        for (const auto &proxy : proxies)
        {
            nlohmann::json pj;
            pj["url"] = proxy.url;
            pj["type"] = proxyTypeToString(proxy.type);
            pj["rolling"] = proxy.rolling;
            pj["enabled"] = proxy.enabled;
            if (!proxy.name.empty())
                pj["name"] = proxy.name;
            proxyArr.push_back(pj);
        }
        j["proxies"] = proxyArr;

        // Per-site VR defaults
        nlohmann::json vrDefaults;
        for (const auto &[slug, vr] : siteVRDefaults)
        {
            vrDefaults[slug] = {
                {"projection", vrProjectionToString(vr.projection)},
                {"stereoMode", vrStereoModeToString(vr.stereoMode)},
                {"fov", vr.fov},
                {"embedMetadata", vr.embedMetadata}};
            if (!vr.customTags.empty())
                vrDefaults[slug]["customTags"] = vr.customTags;
        }
        j["site_vr_defaults"] = vrDefaults;

        // Encoding config
        j["encoding"] = {
            {"encoder", encoderTypeToString(encoding.encoder)},
            {"enable_cuda", encoding.enableCuda},
            {"crf", encoding.crf},
            {"preset", encoding.preset},
            {"copy_audio", encoding.copyAudio},
            {"audio_bitrate", encoding.audioBitrate},
            {"max_width", encoding.maxWidth},
            {"max_height", encoding.maxHeight},
            {"threads", encoding.threads}};

        // Atomic save: write to .tmp, verify, backup existing, then rename
        auto tmpPath = path;
        tmpPath += ".tmp";
        auto bakPath = path;
        bakPath += ".bak";

        {
            std::ofstream f(tmpPath, std::ios::trunc);
            if (!f.is_open())
            {
                spdlog::error("Failed to open temp app config for writing: {}", tmpPath.string());
                return;
            }
            f << j.dump(2);
            f.flush();
            if (!f.good())
            {
                spdlog::error("Failed to write temp app config: {}", tmpPath.string());
                return;
            }
        }

        // Backup existing
        if (std::filesystem::exists(path))
        {
            std::error_code ec;
            std::filesystem::copy_file(path, bakPath,
                                       std::filesystem::copy_options::overwrite_existing, ec);
        }

        // Atomic rename
        std::error_code ec;
        std::filesystem::rename(tmpPath, path, ec);
        if (ec)
        {
            std::filesystem::copy_file(tmpPath, path,
                                       std::filesystem::copy_options::overwrite_existing, ec);
            std::filesystem::remove(tmpPath);
        }
    }

    // Build folder name from format string (Issue #2)
    std::string buildFolderName(const std::string &format, const std::string &username,
                                const std::string &siteSlug)
    {
        std::string result = format;
        // Replace {model} token
        size_t pos = 0;
        while ((pos = result.find("{model}", pos)) != std::string::npos)
        {
            result.replace(pos, 7, username);
            pos += username.length();
        }
        // Replace {site} token
        pos = 0;
        while ((pos = result.find("{site}", pos)) != std::string::npos)
        {
            result.replace(pos, 6, siteSlug);
            pos += siteSlug.length();
        }
        return result;
    }

} // namespace sm

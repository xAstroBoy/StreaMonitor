#include "sites/stripchat.h"
#include "net/mouflon.h"
#include "net/m3u8_parser.h"
#include <random>
#include <algorithm>
#include <cctype>
#include <regex>

namespace sm
{

    namespace
    {
        constexpr const char *kChromeUserAgent =
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) "
            "AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";

        const std::map<std::string, std::string> &stripChatBrowserHeaders()
        {
            static const std::map<std::string, std::string> headers = {
                {"Accept", "application/json, text/plain, */*"},
                {"Accept-Language", "en-US,en;q=0.9"},
                {"Referer", "https://stripchat.com/"},
                {"Sec-Fetch-Dest", "empty"},
                {"Sec-Fetch-Mode", "cors"},
                {"Sec-Fetch-Site", "same-origin"},
            };
            return headers;
        }

        HttpResponse getStripChatApi(HttpClient &client, const std::string &url,
                                     int timeoutSec)
        {
            HttpRequest req;
            req.url = url;
            req.timeoutSec = timeoutSec;
            req.userAgent = kChromeUserAgent;
            req.headers = stripChatBrowserHeaders();
            return client.get(req);
        }

        void configureStripChatBrowserSession(HttpClient &client)
        {
            client.setDefaultUserAgent(kChromeUserAgent);
            client.setDefaultHeaders(stripChatBrowserHeaders());
        }
    } // namespace

    REGISTER_SITE(StripChat);

    // Static members for one-time mouflon init
    bool StripChat::mouflonInitialized_ = false;
    std::mutex StripChat::mouflonInitMutex_;

    // Generate 16 random alphanumeric chars (Python: uniq parameter)
    static std::string generateUniq()
    {
        static const char chars[] = "abcdefghijklmnopqrstuvwxyz0123456789";
        // thread_local to avoid data races from multiple bot threads
        thread_local std::mt19937 rng(std::random_device{}());
        std::uniform_int_distribution<> dist(0, sizeof(chars) - 2);
        std::string result;
        result.reserve(16);
        for (int i = 0; i < 16; i++)
            result += chars[dist(rng)];
        return result;
    }

    StripChat::StripChat(const std::string &username)
        : SitePlugin(kSiteName, kSiteSlug, username)
    {
        sleepOnRateLimit_ = 120;
        sleepOnError_ = 5; // Fast retry — outer loop gets fresh URL from different CDN edge
        maxConsecutiveErrors_ = 200;
        // Mouflon init is lazy — done on first checkStatus/getVideoUrl call
        // so it doesn't block the UI thread at startup.
    }

    StripChat::StripChat(const std::string &siteName, const std::string &siteSlug,
                         const std::string &username)
        : SitePlugin(siteName, siteSlug, username)
    {
        sleepOnRateLimit_ = 120;
        sleepOnError_ = 5;
        maxConsecutiveErrors_ = 200;
        // Mouflon init is lazy — done on first checkStatus/getVideoUrl call
    }

    void StripChat::ensureMouflonInit()
    {
        std::lock_guard lock(mouflonInitMutex_);
        if (!mouflonInitialized_)
        {
            HttpClient tmpHttp;
            // curl_cffi's Python implementation uses a Chrome-impersonating
            // session for this request.  Keep the native session consistently
            // Chrome-shaped for both the static config and the MMP assets.
            configureStripChatBrowserSession(tmpHttp);
            MouflonKeys::instance().initialize(tmpHttp);
            mouflonInitialized_ = true;
        }
    }

    std::string StripChat::getWebsiteUrl() const
    {
        return "https://stripchat.com/" + username();
    }

    std::string StripChat::getPreviewUrl() const
    {
        // Extract from cached API response: user.user.previewUrl or snapshotUrl
        try
        {
            if (lastInfo_.is_null())
                return "";
            auto userOuter = lastInfo_.value("user", nlohmann::json::object());
            auto userInner = userOuter.value("user", nlohmann::json::object());
            std::string url = userInner.value("previewUrl", "");
            if (url.empty())
                url = userInner.value("snapshotUrl", "");
            if (url.empty())
                url = userInner.value("avatarUrl", "");
            return url;
        }
        catch (...)
        {
            return "";
        }
    }

    // "Cloudflare" here is a label for several different blocks (403 page,
    // StripChat's own 418, 5xx).  Log what actually came back so a
    // per-model block can be told apart from a real Cloudflare challenge.
    void StripChat::logBlockedResponse(const HttpResponse &resp)
    {
        std::string snippet = resp.body.substr(0, 200);
        for (char &c : snippet)
            if (c == '\n' || c == '\r')
                c = ' ';
        auto it = resp.headers.find("server");
        logger_->warn("Blocked response for model {}: HTTP {} server={} body: {}",
                      modelId_, resp.statusCode,
                      it != resp.headers.end() ? it->second : "?", snippet);
    }

    Status StripChat::checkStatus()
    {
        // Lazy mouflon init — runs once, on first status check (not in constructor)
        ensureMouflonInit();

        // StripChat removed the reliable room-ID path from the /cam payload.
        // Resolve it independently, as the current Python site patch does.
        // A lookup failure is non-fatal because /cam is still authoritative
        // for status and stream metadata.
        if (modelId_ == 0)
            resolveModelId();

        // The username /cam endpoint is currently blocked (HTTP 418). Resolve
        // once through /user-ids and use the working numeric /models/{id}/cam
        // endpoint instead.
        if (modelId_ == 0)
        {
            // Only a real "not found" means the model doesn't exist.  A
            // Cloudflare/418/429/5xx/network failure here used to report
            // NotExist, which stops (or auto-removes!) the bot.
            const long code = lastResolveStatus_;
            setLastError("Failed to resolve numeric user ID", static_cast<int>(code));
            logger_->warn("Could not resolve ID for {} (HTTP {})", username(), code);
            if (code == 404 || code == 200)
                return Status::NotExist;
            if (code == 0)
                return Status::ConnectionError;
            if (code == 403 || code == 418 || code == 503)
                return Status::Cloudflare;
            if (code == 429)
                return Status::RateLimit;
            return Status::Error;
        }

        // ✅ CORRECT ENDPOINT: use the numeric ID, not the username
        std::string url = "https://stripchat.com/api/front/v2/models/" +
                  std::to_string(modelId_) + "/cam?uniq=" + generateUniq();

        auto resp = getStripChatApi(http(), url, 30);

        // Connection error (DNS, timeout, etc.) — NOT a rate limit!
        if (resp.isConnectionError())
        {
            setLastError("Connection error: " + resp.error, 0);
            logger_->warn("Connection error: {}", resp.error);
            return Status::ConnectionError;
        }

        if (resp.isNotFound())
        {
            setLastError("User not found (404)", resp.statusCode);
            logger_->info("User not found");
            return Status::NotExist;
        }
        if (resp.statusCode == 403)
        {
            // Python: check for Cloudflare
            if (resp.body.find("cloudflare") != std::string::npos ||
                resp.body.find("Cloudflare") != std::string::npos)
            {
                setLastError("Cloudflare challenge detected", resp.statusCode);
                logBlockedResponse(resp);
                return Status::Cloudflare;
            }
            setLastError("Forbidden (403)", resp.statusCode);
            return Status::Restricted;
        }
        if (resp.isServerError())
        {
            setLastError("Server error: " + std::to_string(resp.statusCode), resp.statusCode);
            logger_->warn("Server error: {}", resp.statusCode);
            return Status::RateLimit;
        }
        if (resp.statusCode == 418)
        {
            setLastError("Blocked as bot/teapot (418)", resp.statusCode);
            logBlockedResponse(resp);
            return Status::Cloudflare;  // Treat like rate limit with backoff
        }
        if (resp.isRateLimit())
        {
            setLastError("Rate limited (429)", resp.statusCode);
            return Status::RateLimit;
        }
        if (resp.statusCode >= 500)
        {
            if (resp.body.find("cloudflare") != std::string::npos ||
                resp.body.find("Cloudflare") != std::string::npos)
            {
                setLastError("Cloudflare 5xx error", resp.statusCode);
                logBlockedResponse(resp);
                return Status::Cloudflare;
            }
            setLastError("Server error: " + std::to_string(resp.statusCode), resp.statusCode);
            return Status::RateLimit;
        }
        if (!resp.ok())
        {
            setLastError("HTTP error: " + std::to_string(resp.statusCode), resp.statusCode);
            logger_->warn("HTTP {}", resp.statusCode);
            return Status::Error; // Unknown HTTP error, not necessarily rate limit
        }

        try {
            auto json = nlohmann::json::parse(resp.body);
            lastInfo_ = json;
            setLastApiResponse(resp.body);

            // Safe extraction for objects (fixes #370 parse errors)
            auto safeObject = [](const nlohmann::json& j, const std::string& key) -> nlohmann::json {
                if (j.contains(key) && j[key].is_object()) {
                    return j[key];
                }
                return nlohmann::json::object();
            };

            auto userOuter = safeObject(json, "user");
            auto userInner = safeObject(userOuter, "user");
            auto cam = safeObject(json, "cam");

            // Check user deletion / geo ban
            bool isDeleted = userInner.value("isDeleted", false);
            if (isDeleted) return Status::Deleted;

            bool isGeoBanned = userOuter.value("isGeoBanned", false);
            if (isGeoBanned) return Status::Restricted;

            // Status from userInner
            std::string status = userInner.value("status", "");
            std::string statusLower = status;
            std::transform(statusLower.begin(), statusLower.end(), statusLower.begin(), ::tolower);

            // ID from userInner (fallback from resolveModelId)
            if (userInner.contains("id")) {
                int64_t id = 0;
                if (userInner["id"].is_number_integer()) id = userInner["id"].get<int64_t>();
                else if (userInner["id"].is_string()) id = std::stoll(userInner["id"].get<std::string>());
                if (id != 0) {
                    modelId_ = id;
                    setRoomId(std::to_string(modelId_));
                }
            }

            // Username case fix
            std::string apiUsername = userInner.value("username", "");
            if (!apiUsername.empty() && apiUsername != username()) {
                logger_->info("Username case fix: {} → {}", username(), apiUsername);
                setUsername(apiUsername);
            }

            // Gender
            std::string genderStr;
            if (userInner.contains("broadcastGender") && userInner["broadcastGender"].is_string())
                genderStr = userInner["broadcastGender"].get<std::string>();
            else if (userInner.contains("genderCategory") && userInner["genderCategory"].is_string())
                genderStr = userInner["genderCategory"].get<std::string>();
            else if (userInner.contains("gender") && userInner["gender"].is_string())
                genderStr = userInner["gender"].get<std::string>();
            std::transform(genderStr.begin(), genderStr.end(), genderStr.begin(),
                           [](unsigned char ch) { return static_cast<char>(std::tolower(ch)); });
            if (genderStr == "female")
                setGender(Gender::Female);
            else if (genderStr == "male")
                setGender(Gender::Male);
            else if (genderStr == "couple")
                setGender(Gender::Couple);
            else if (genderStr == "trans")
                setGender(Gender::Trans);

            // Country
            std::string country = userInner.value("country", "");
            if (!country.empty()) setCountry(country);

            // Mobile hint – safe access to broadcastSettings inside cam
            bool apiMobileHint = false;
            if (cam.contains("broadcastSettings") && cam["broadcastSettings"].is_object()) {
                apiMobileHint = cam["broadcastSettings"].value("isMobile", false);
            }
            if (!apiMobileHint) {
                apiMobileHint = userInner.value("isMobile", false);
            }
            apiMobileHint_ = apiMobileHint;

            // Stream name – only if cam is an object and has streamName
            hlsStreamName_ = (cam.contains("streamName") && cam["streamName"].is_string())
                            ? cam["streamName"].get<std::string>()
                            : "";
            // Dec 2026: /cam no longer carries cam.streamName (only an empty
            // userStreamName + webRTCAppKey) — the player now gets it from
            // /v2/broadcasts/{id}.  Without this every recording failed with
            // "Missing stream name".
            if (hlsStreamName_.empty() && userInner.contains("streamName") &&
                userInner["streamName"].is_string())
                hlsStreamName_ = userInner["streamName"].get<std::string>();
            if (hlsStreamName_.empty() && modelId_ != 0 &&
                (userInner.value("isLive", false) || statusLower == "public"))
                hlsStreamName_ = fetchBroadcastStreamName();

            // Availability flags
            bool isCamAvailable = (cam.contains("isCamAvailable") && cam["isCamAvailable"].is_boolean())
                                ? cam["isCamAvailable"].get<bool>()
                                : false;
            bool isLive = userInner.value("isLive", false);

            // Status mapping (the rest stays exactly the same as yours)
            if (statusLower == "public") {
                if (isCamAvailable || isLive) return Status::Public;
                return Status::Online;
            }

            if (statusLower == "private" || statusLower == "groupshow" ||
                statusLower == "p2p" || statusLower == "virtualprivate" ||
                statusLower == "p2pvoice" || statusLower == "p2pvideo" ||
                statusLower == "recordingprivate") {
                if (config_ && config_->spyPrivateEnabled && !config_->stripchatCookies.empty()) {
                    logger_->info("Model in {} — spy recording enabled", status);
                    isSpyRecording_ = true;
                    return Status::Public;
                }
                isSpyRecording_ = false;
                return Status::Private;
            }

            if (statusLower == "off" || statusLower == "idle") return Status::Offline;
            if (statusLower == "connected") return Status::Online;

            logger_->debug("Unknown StripChat status: {}", status);
            return Status::Offline;

        } catch (const std::exception &e) {
            setLastError(std::string("JSON parse error: ") + e.what(), 0);
            logger_->error("Parse error: {}", e.what());
            return Status::RateLimit;
        }
    }

    bool StripChat::resolveModelId()
    {
        const auto currentUsername = username();
        const auto url = "https://stripchat.com/api/front/users/user-ids/" +
                         HttpClient::urlEncode(currentUsername);
        const auto resp = getStripChatApi(http(), url, 30);
        lastResolveStatus_ = resp.statusCode; // 0 = network failure; read by checkStatus()

        if (resp.isConnectionError())
        {
            logger_->warn("Failed to get room ID for {}: {}", currentUsername, resp.error);
            return false;
        }
        if (!resp.ok())
        {
            logger_->warn("Failed to get room ID for {}: HTTP {}",
                          currentUsername, resp.statusCode);
            return false;
        }

        try
        {
            const auto data = nlohmann::json::parse(resp.body);
            if (!data.contains("id"))
                return false;

            int64_t id = 0;
            if (data["id"].is_number_integer())
                id = data["id"].get<int64_t>();
            else if (data["id"].is_string())
                id = std::stoll(data["id"].get<std::string>());

            if (id == 0)
                return false;

            modelId_ = id;
            logger_->info("Resolved model ID for {}: {}", currentUsername, modelId_);
            setRoomId(std::to_string(modelId_));
            return true;
        }
        catch (const std::exception &e)
        {
            logger_->warn("Failed to parse room ID response for {}: {}",
                          currentUsername, e.what());
            return false;
        }
    }

    std::string StripChat::fetchBroadcastStreamName()
    {
        const std::string id = std::to_string(modelId_);
        auto resp = getStripChatApi(http(),
                                    "https://stripchat.com/api/front/v2/broadcasts/" + id, 15);
        if (resp.ok())
        {
            try
            {
                auto j = nlohmann::json::parse(resp.body);
                auto item = j.value("item", nlohmann::json::object());
                if (item.value("isMobile", false))
                    apiMobileHint_ = true;
                std::string name = item.value("streamName", std::string{});
                if (!name.empty())
                    return name;
            }
            catch (const std::exception &e)
            {
                logger_->debug("broadcasts parse error: {}", e.what());
            }
        }
        else
        {
            logger_->debug("broadcasts lookup HTTP {} — using model ID as stream name",
                           resp.statusCode);
        }
        // The HLS stream name has always equalled the numeric model ID for
        // regular public shows (edge-hls…/hls/<id>/master/<id>_auto.m3u8).
        return id;
    }

    std::string StripChat::getVideoUrl()
    {
        ensureMouflonInit();

        if (hlsStreamName_.empty())
        {
            logger_->warn("Missing stream name");
            return "";
        }

        // Issue #8: If we're in spy mode, try to get the spy stream URL first
        if (isSpyRecording_)
        {
            auto spyUrl = getSpyStreamUrl();
            if (!spyUrl.empty())
            {
                logger_->info("Using spy stream URL");
                return spyUrl;
            }
            logger_->warn("Failed to get spy stream URL, falling back to normal URL");
        }

        // Use the mouflon key system to get authenticated playlist URLs
        auto url = getPlaylistWithKeys();
        if (!url.empty())
            return url;

        // Fallback: try without mouflon (will likely get ads)
        logger_->warn("CDN playlist unavailable with mouflon keys, trying unauthenticated fallback");

        std::string vr = isVr_ ? "_vr" : "";
        // The VR master carries "_auto" exactly like the flat one does. Captured
        // from the site's own VR player, which asks for
        //   https://edge-hls.doppiocdn.media/hls/<id>_vr/master/<id>_vr_auto.m3u8
        // Leaving it off here made every VR fallback 404.
        std::string autoSuffix = "_auto";

        static const std::vector<std::string> tlds = {"media", "org", "com", "net", "live"};
        for (const auto &tld : tlds)
        {
            std::string masterUrl = "https://edge-hls.doppiocdn." + tld +
                                    "/hls/" + hlsStreamName_ + vr +
                                    "/master/" + hlsStreamName_ + vr + autoSuffix + ".m3u8";
            auto testResp = http().get(masterUrl, 10);
            if (testResp.ok())
                return selectResolution(masterUrl);
        }

        return "";
    }

    std::string StripChat::getPlaylistWithKeys()
    {
        auto &mouflon = MouflonKeys::instance();

        std::string vr = isVr_ ? "_vr" : "";
        // "_auto" for VR too — see the note on the fallback path above.
        std::string autoSuffix = "_auto";

        // CDN hosts to try (Python shuffles these)
        // doppiocdn.media is what the site itself uses now (hlsPlaylist fields)
        std::vector<std::string> cdnHosts = {"doppiocdn.media", "doppiocdn.org", "doppiocdn.com",
                                             "doppiocdn.net", "doppiocdn.live"};
        {
            thread_local std::mt19937 rng(std::random_device{}());
            std::shuffle(cdnHosts.begin(), cdnHosts.end(), rng);
        }

        // Retry loop: model might have just gone live, CDN propagation lags
        constexpr int maxAttempts = 5;
        constexpr int retryDelaySec = 3;

        for (int attempt = 0; attempt < maxAttempts; attempt++)
        {
            if (stopRequested())
                return "";

            HttpResponse result;
            std::string playlistUrl;

            for (const auto &host : cdnHosts)
            {
                if (stopRequested())
                    return "";
                playlistUrl = "https://edge-hls." + host +
                              "/hls/" + hlsStreamName_ + vr +
                              "/master/" + hlsStreamName_ + vr + autoSuffix + ".m3u8";

                logger_->debug("Fetching playlist from: {}", playlistUrl);
                result = http().get(playlistUrl, 10);

                if (result.ok())
                {
                    logger_->debug("Playlist OK from {}", host);
                    break;
                }
                else
                {
                    logger_->debug("Playlist {} from {}", result.statusCode, host);
                    result = HttpResponse{}; // reset
                }
            }

            if (!result.ok())
            {
                if (attempt < maxAttempts - 1)
                {
                    logger_->info("Playlist not on any CDN yet, waiting {}s... (attempt {}/{})",
                                  retryDelaySec, attempt + 1, maxAttempts);
                    std::this_thread::sleep_for(std::chrono::seconds(retryDelaySec));
                    std::shuffle(cdnHosts.begin(), cdnHosts.end(), std::mt19937(std::random_device{}()));
                    continue;
                }
                logger_->error("Failed to fetch playlist from any CDN host");
                return "";
            }

            auto m3u8Doc = result.body;
            logger_->debug("M3U8 content (first 200): {}", m3u8Doc.substr(0, 200));

            // Extract mouflon keys from the master playlist
            auto mouflonInfo = mouflon.extractFromPlaylist(m3u8Doc);
            logger_->debug("Mouflon: psch={}, pkey={}, pdkey={}",
                           mouflonInfo.psch,
                           mouflonInfo.pkey,
                           mouflonInfo.pdkey.empty() ? "(none)" : "***");

            if (mouflonInfo.pkey.empty())
            {
                logger_->warn("No mouflon pkey found in playlist — keys may not be extracted");
                auto keys = mouflon.getKeys();
                logger_->debug("Known keys: {}", keys.size());
            }

            // Parse master playlist to get variants
            if (!M3U8Parser::isMasterPlaylist(m3u8Doc))
            {
                // It's already a media playlist — add keys if we have them
                if (!mouflonInfo.pkey.empty())
                    return mouflon.rewriteVariantUrl(playlistUrl, mouflonInfo.psch,
                                                     mouflonInfo.pkey, mouflonInfo.pdkey);
                return playlistUrl;
            }

            // Store master URL for SegmentFeeder orientation monitoring
            setMasterUrl(playlistUrl);

            auto master = M3U8Parser::parseMaster(m3u8Doc, playlistUrl);
            if (master.variants.empty())
            {
                logger_->warn("No variants in master playlist");
                return "";
            }

            // Check if any variant is portrait — store for ModelGroup probing
            {
                bool anyPortrait = false;
                for (const auto &v : master.variants)
                {
                    if (v.width > 0 && v.height > 0 && isPortraitStream(v.width, v.height))
                    {
                        anyPortrait = true;
                        break;
                    }
                }
                setMasterPortrait(anyPortrait);
            }

            // Select best resolution
            int wantedRes = config_ ? config_->wantedResolution : 99999;
            ResolutionPref pref = config_ ? config_->resolutionPref : ResolutionPref::Closest;
            auto selected = M3U8Parser::selectVariant(master, wantedRes, pref);

            if (!selected)
            {
                logger_->error("Could not select a resolution variant");
                return "";
            }

            logger_->info("Selected quality: {}x{}", selected->width, selected->height);

            // Store selected resolution for stats reporting
            setRecordingResolution(selected->width, selected->height);

            // Resolve the variant URL
            auto variantUrl = M3U8Parser::resolveUrl(playlistUrl, selected->url);

            // Rewrite with mouflon keys for authentication
            if (!mouflonInfo.pkey.empty())
            {
                variantUrl = mouflon.rewriteVariantUrl(variantUrl, mouflonInfo.psch,
                                                       mouflonInfo.pkey, mouflonInfo.pdkey);
                logger_->info("Rewritten URL with mouflon keys: {}...",
                              variantUrl.substr(0, std::min<size_t>(80, variantUrl.size())));
            }

            return variantUrl;
        }

        return "";
    }

    // ─────────────────────────────────────────────────────────────────
    // Spy private stream URL (Issue #8)
    // Attempts to access the private/spy stream using Stripchat session cookies.
    // Requires valid authentication cookies in config.
    // ─────────────────────────────────────────────────────────────────
    std::string StripChat::getSpyStreamUrl()
    {
        if (!config_ || config_->stripchatCookies.empty() || modelId_ == 0)
            return "";

        // Try to initiate/join a spy session via the Stripchat API
        std::string spyUrl = "https://stripchat.com/api/front/v2/models/" +
                             std::to_string(modelId_) + "/spyOn";

        HttpRequest req;
        req.url = spyUrl;
        req.method = "POST";
        req.body = "{}";
        req.contentType = "application/json";
        req.timeoutSec = 15;
        req.userAgent = config_->userAgent;
        req.cookieString = config_->stripchatCookies;
        req.headers["Referer"] = "https://stripchat.com/" + username();
        req.headers["Origin"] = "https://stripchat.com";

        HttpClient authHttp;
        auto resp = authHttp.execute(req);

        if (resp.ok())
        {
            try
            {
                auto json = nlohmann::json::parse(resp.body);

                // The spy response may contain stream info or a redirect URL
                // Check for various possible response formats
                if (json.contains("streamName"))
                {
                    std::string spyStreamName = json["streamName"].get<std::string>();
                    logger_->info("Spy session started, stream: {}", spyStreamName);
                    hlsStreamName_ = spyStreamName;
                    return getPlaylistWithKeys();
                }
                if (json.contains("url"))
                {
                    std::string directUrl = json["url"].get<std::string>();
                    logger_->info("Got direct spy stream URL");
                    return directUrl;
                }
                if (json.contains("hlsUrl"))
                {
                    return json["hlsUrl"].get<std::string>();
                }

                // If the API returned success but no stream URL,
                // the spy session may be active and the normal CDN URL
                // now serves the private stream with cookies
                logger_->info("Spy session confirmed, trying CDN with auth cookies");
                return getPlaylistWithKeys();
            }
            catch (const std::exception &e)
            {
                logger_->error("Spy response parse error: {}", e.what());
            }
        }
        else
        {
            logger_->warn("Spy API returned {}: {}",
                          resp.statusCode,
                          resp.body.substr(0, 200));

            // If 402 (Payment Required) — not enough tokens
            if (resp.statusCode == 402)
                logger_->error("Spy requires tokens — insufficient balance");
            // If 403 — spy not allowed for this show type
            else if (resp.statusCode == 403)
                logger_->error("Spy not available for this show type");
        }

        return "";
    }

} // namespace sm

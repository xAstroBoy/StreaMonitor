#pragma once

// ─────────────────────────────────────────────────────────────────
// StreaMonitor C++ — Chaturbate site plugin
// ─────────────────────────────────────────────────────────────────

#include "core/site_plugin.h"
#include <nlohmann/json.hpp>

namespace sm
{

    class Chaturbate : public SitePlugin
    {
    public:
        static constexpr const char *kSiteName = "Chaturbate";
        static constexpr const char *kSiteSlug = "CB";

        explicit Chaturbate(const std::string &username);

        Status checkStatus() override;
        std::string getVideoUrl() override;
        std::string getWebsiteUrl() const override;
        std::string getPreviewUrl() const override
        {
            return "https://roomimg.stream.highwebmedia.com/ri/" + username() + ".jpg";
        }
        bool supportsBulkUpdate() const override { return true; }
        // N_m3u8DL-RE (.NET/Schannel TLS) and FFmpeg's own HTTP stack are both
        // rejected by the mmcdn edge ("403 w3: Forbidden") since CB's CDN
        // started fingerprinting TLS.  Every playlist/segment must go through
        // HttpClient (browser-impersonating libcurl) via the SegmentFeeder.
        bool preferExternalRecorder() const override { return false; }
        bool allowFfmpegNetworkFetch() const override { return false; }

        // LL-HLS master tokens are single-use ("403 w3: session_duplicated"
        // on a 2nd fetch) — orientation checks need a new one each time.
        bool masterUrlIsSingleUse() const override { return true; }
        std::string freshMasterUrl() override;
        std::string getFreshStreamUrl() override;

        std::pair<std::string, std::vector<std::string>> getSiteColor() const override
        {
            return {"magenta", {}};
        }

    private:
        Status parseRoomStatus(const std::string &roomStatus, bool hasUrl) const;
        std::string buildCmafUrl(const std::string &url) const;

        nlohmann::json lastInfo_;
        std::vector<std::string> backupEndpoints_;
        int requestFailureCount_ = 0;
    };

} // namespace sm

#include "net/http_client.h"
#include <curl/curl.h>
#include <spdlog/spdlog.h>
#include <thread>
#include <algorithm>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <filesystem>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#else
#include <dlfcn.h>
#endif

namespace sm
{

    // ─────────────────────────────────────────────────────────────────
    // libcurl dispatch table — bundled libcurl or libcurl-impersonate
    //
    // Chaturbate's mmcdn edge (and increasingly other CDNs) rejects any
    // TLS ClientHello that isn't a real browser's: stock libcurl
    // (OpenSSL/Schannel), FFmpeg, streamlink and .NET all get
    // "403 w3: Forbidden" even with identical headers, while a Chrome
    // fingerprint gets 200.  libcurl-impersonate (BoringSSL build of
    // curl, the engine behind Python's curl_cffi) produces a genuine
    // Chrome ClientHello + HTTP/2 SETTINGS.  It is loaded at runtime
    // from next to the executable so it stays optional: when it's
    // missing everything falls back to the statically linked libcurl.
    //
    // Both libraries share the public libcurl ABI (option ids, enum
    // values), so one table of function pointers serves either.  A handle
    // must only ever be used with the library that created it — every
    // curl call in this file goes through api().
    //
    // STRMNTR_IMPERSONATE=off disables it; =<target> picks the browser
    // (default chrome154; see the DLL for the list, e.g. firefox160).
    // ─────────────────────────────────────────────────────────────────
    namespace
    {
        struct CurlApi
        {
            CURL *(*easy_init)() = nullptr;
            void (*easy_cleanup)(CURL *) = nullptr;
            void (*easy_reset)(CURL *) = nullptr;
            CURLcode (*easy_setopt)(CURL *, CURLoption, ...) = nullptr;
            CURLcode (*easy_perform)(CURL *) = nullptr;
            CURLcode (*easy_getinfo)(CURL *, CURLINFO, ...) = nullptr;
            const char *(*easy_strerror)(CURLcode) = nullptr;
            char *(*easy_escape)(CURL *, const char *, int) = nullptr;
            void (*free_)(void *) = nullptr;
            struct curl_slist *(*slist_append)(struct curl_slist *, const char *) = nullptr;
            void (*slist_free_all)(struct curl_slist *) = nullptr;
            CURLcode (*global_init)(long) = nullptr;
            void (*global_cleanup)() = nullptr;
            CURLcode (*impersonate)(CURL *, const char *, int) = nullptr;

            std::string target;  // browser target when impersonating
            std::string libPath; // loaded library (empty = bundled libcurl)

            bool impersonating() const { return impersonate != nullptr && !target.empty(); }
        };

        void useBundledCurl(CurlApi &a)
        {
            a = CurlApi{};
            a.easy_init = &curl_easy_init;
            a.easy_cleanup = &curl_easy_cleanup;
            a.easy_reset = &curl_easy_reset;
            a.easy_setopt = &curl_easy_setopt;
            a.easy_perform = &curl_easy_perform;
            a.easy_getinfo = &curl_easy_getinfo;
            a.easy_strerror = &curl_easy_strerror;
            a.easy_escape = &curl_easy_escape;
            a.free_ = &curl_free;
            a.slist_append = &curl_slist_append;
            a.slist_free_all = &curl_slist_free_all;
            a.global_init = &curl_global_init;
            a.global_cleanup = &curl_global_cleanup;
        }

        std::filesystem::path executableDir()
        {
#ifdef _WIN32
            wchar_t buf[MAX_PATH * 4];
            DWORD n = GetModuleFileNameW(nullptr, buf, static_cast<DWORD>(std::size(buf)));
            if (n == 0 || n >= std::size(buf))
                return {};
            return std::filesystem::path(buf).parent_path();
#else
            std::error_code ec;
            auto p = std::filesystem::read_symlink("/proc/self/exe", ec);
            return ec ? std::filesystem::path{} : p.parent_path();
#endif
        }

        void *openLibrary(const std::filesystem::path &p)
        {
#ifdef _WIN32
            // LOAD_WITH_ALTERED_SEARCH_PATH: resolve the DLL's own deps from
            // its folder, never from the current directory.
            return reinterpret_cast<void *>(
                LoadLibraryExW(p.wstring().c_str(), nullptr, LOAD_WITH_ALTERED_SEARCH_PATH));
#else
            return dlopen(p.string().c_str(), RTLD_NOW | RTLD_LOCAL);
#endif
        }

        void *findSymbol(void *lib, const char *name)
        {
#ifdef _WIN32
            return reinterpret_cast<void *>(GetProcAddress(static_cast<HMODULE>(lib), name));
#else
            return dlsym(lib, name);
#endif
        }

        template <typename Fn>
        bool bind(void *lib, const char *name, Fn &out)
        {
            out = reinterpret_cast<Fn>(findSymbol(lib, name));
            return out != nullptr;
        }

        bool tryLoadImpersonate(CurlApi &a, const std::string &target)
        {
            const auto dir = executableDir();
#ifdef _WIN32
            const std::vector<std::filesystem::path> candidates = {
                dir / "libcurl-impersonate.dll"};
#else
            const std::vector<std::filesystem::path> candidates = {
                dir / "libcurl-impersonate.so", dir / "libcurl-impersonate.so.4",
                "libcurl-impersonate.so", "libcurl-impersonate.so.4"};
#endif
            for (const auto &path : candidates)
            {
                // Absolute candidates must exist; bare names go to the loader's search.
                if (path.has_parent_path() && !std::filesystem::exists(path))
                    continue;
                void *lib = openLibrary(path);
                if (!lib)
                    continue;

                CurlApi l;
                bool ok = bind(lib, "curl_easy_init", l.easy_init) &&
                          bind(lib, "curl_easy_cleanup", l.easy_cleanup) &&
                          bind(lib, "curl_easy_reset", l.easy_reset) &&
                          bind(lib, "curl_easy_setopt", l.easy_setopt) &&
                          bind(lib, "curl_easy_perform", l.easy_perform) &&
                          bind(lib, "curl_easy_getinfo", l.easy_getinfo) &&
                          bind(lib, "curl_easy_strerror", l.easy_strerror) &&
                          bind(lib, "curl_easy_escape", l.easy_escape) &&
                          bind(lib, "curl_free", l.free_) &&
                          bind(lib, "curl_slist_append", l.slist_append) &&
                          bind(lib, "curl_slist_free_all", l.slist_free_all) &&
                          bind(lib, "curl_global_init", l.global_init) &&
                          bind(lib, "curl_global_cleanup", l.global_cleanup) &&
                          bind(lib, "curl_easy_impersonate", l.impersonate);
                if (!ok)
                {
                    spdlog::warn("HTTP: {} lacks the curl-impersonate API, ignoring it",
                                 path.string());
                    continue; // library intentionally left loaded (cheap, avoids dangling)
                }

                // Probe the target once so a typo falls back cleanly instead
                // of failing every single request.
                CURL *probe = l.easy_init();
                CURLcode rc = probe ? l.impersonate(probe, target.c_str(), 1) : CURLE_FAILED_INIT;
                if (probe)
                    l.easy_cleanup(probe);
                if (rc != CURLE_OK)
                {
                    spdlog::warn("HTTP: curl-impersonate rejected target '{}' (code {}), "
                                 "using bundled libcurl",
                                 target, static_cast<int>(rc));
                    return false;
                }

                l.target = target;
                l.libPath = path.string();
                a = l;
                return true;
            }
            return false;
        }

        CurlApi &api()
        {
            static CurlApi instance = []
            {
                CurlApi a;
                useBundledCurl(a);

                std::string target = "chrome154";
                if (const char *env = std::getenv("STRMNTR_IMPERSONATE"); env && *env)
                    target = env;
                std::string lower = target;
                std::transform(lower.begin(), lower.end(), lower.begin(), ::tolower);
                if (lower == "off" || lower == "0" || lower == "false" || lower == "none")
                    return a;

                tryLoadImpersonate(a, target);
                return a;
            }();
            return instance;
        }

        // Some CDNs refuse playlist/segment requests that don't carry the
        // site's Origin/Referer — the browser always sends them because the
        // player runs on the site's page.  Callers such as the SegmentFeeder
        // use bare clients, so add them here by host when absent.
        std::string hostOf(const std::string &url)
        {
            auto start = url.find("://");
            start = (start == std::string::npos) ? 0 : start + 3;
            auto end = url.find_first_of(":/?#", start);
            std::string host = url.substr(start, end == std::string::npos ? std::string::npos : end - start);
            std::transform(host.begin(), host.end(), host.begin(), ::tolower);
            return host;
        }

        bool hostEndsWith(const std::string &host, const std::string &suffix)
        {
            return host == suffix ||
                   (host.size() > suffix.size() &&
                    host.compare(host.size() - suffix.size(), suffix.size(), suffix) == 0 &&
                    host[host.size() - suffix.size() - 1] == '.');
        }

        bool hasHeader(const std::map<std::string, std::string> &headers, const char *name)
        {
            for (const auto &[k, v] : headers)
            {
                if (k.size() == strlen(name) &&
                    std::equal(k.begin(), k.end(), name, [](char a, char b)
                               { return ::tolower(static_cast<unsigned char>(a)) ==
                                        ::tolower(static_cast<unsigned char>(b)); }))
                    return true;
            }
            return false;
        }

        void addSiteHeaders(const std::string &url, std::map<std::string, std::string> &headers)
        {
            const auto host = hostOf(url);
            if (hostEndsWith(host, "mmcdn.com")) // Chaturbate live edge (LL-HLS)
            {
                if (!hasHeader(headers, "Referer"))
                    headers["Referer"] = "https://chaturbate.com/";
                if (!hasHeader(headers, "Origin"))
                    headers["Origin"] = "https://chaturbate.com";
            }
        }
    } // namespace

    bool HttpClient::browserImpersonationActive() { return api().impersonating(); }
    std::string HttpClient::impersonationTarget() { return api().impersonating() ? api().target : ""; }

    // ─────────────────────────────────────────────────────────────────
    // CURL write callbacks
    // ─────────────────────────────────────────────────────────────────
    static size_t writeStringCallback(void *contents, size_t size, size_t nmemb, void *userp)
    {
        auto &str = *static_cast<std::string *>(userp);
        str.append(static_cast<char *>(contents), size * nmemb);
        return size * nmemb;
    }

    static size_t writeFileCallback(void *contents, size_t size, size_t nmemb, void *userp)
    {
        auto &f = *static_cast<std::ofstream *>(userp);
        f.write(static_cast<char *>(contents), size * nmemb);
        return size * nmemb;
    }

    static size_t headerCallback(char *buffer, size_t size, size_t nitems, void *userp)
    {
        auto &headers = *static_cast<std::map<std::string, std::string> *>(userp);
        std::string line(buffer, size * nitems);
        auto colon = line.find(':');
        if (colon != std::string::npos)
        {
            std::string key = line.substr(0, colon);
            std::string val = line.substr(colon + 1);
            // Trim whitespace
            val.erase(0, val.find_first_not_of(" \t\r\n"));
            val.erase(val.find_last_not_of(" \t\r\n") + 1);
            // Lowercase key
            std::transform(key.begin(), key.end(), key.begin(), ::tolower);
            headers[key] = val;
        }
        return size * nitems;
    }

    // Progress callback — returning non-zero makes curl abort the transfer
    // (CURLE_ABORTED_BY_CALLBACK).  Polled roughly once per second even
    // when no data flows, so a stuck connect/read is cut off promptly.
    static int abortProgressCallback(void *userp, curl_off_t, curl_off_t, curl_off_t, curl_off_t)
    {
        auto &check = *static_cast<std::function<bool()> *>(userp);
        return check() ? 1 : 0;
    }

    static void installAbortCheck(CURL *c, std::function<bool()> *check)
    {
        if (!check || !*check)
            return;
        api().easy_setopt(c, CURLOPT_XFERINFOFUNCTION, abortProgressCallback);
        api().easy_setopt(c, CURLOPT_XFERINFODATA, check);
        api().easy_setopt(c, CURLOPT_NOPROGRESS, 0L);
    }

    // Applied right after init/reset: curl_easy_reset() also wipes the
    // impersonation settings, so this must run before every transfer.
    // default_headers=1 installs the browser's own header set (UA,
    // sec-ch-ua*, Accept, Accept-Encoding, …) as *base* headers; options
    // set afterwards (CURLOPT_HTTPHEADER) are merged on top of them.
    static void applyImpersonation(CURL *c)
    {
        auto &a = api();
        if (a.impersonating())
            a.impersonate(c, a.target.c_str(), 1);
    }

    // ─────────────────────────────────────────────────────────────────
    // HttpClient::Impl
    // ─────────────────────────────────────────────────────────────────
    struct HttpClient::Impl
    {
        CURL *curl = nullptr;
        std::string defaultUA;
        int defaultTimeout = 30;
        bool verifySsl = true;
        std::map<std::string, std::string> defaultHeaders;
        std::string proxyUrl;
        long proxyType = 0; // CURLPROXY_HTTP
        std::mutex mutex;   // one CURL handle is not thread-safe
        std::function<bool()> abortCheck; // true → abort in-flight/new requests

        Impl()
        {
            curl = api().easy_init();
        }

        ~Impl()
        {
            if (curl)
                api().easy_cleanup(curl);
        }

        void applyProxy(CURL *c)
        {
            if (!proxyUrl.empty())
            {
                api().easy_setopt(c, CURLOPT_PROXY, proxyUrl.c_str());
                api().easy_setopt(c, CURLOPT_PROXYTYPE, proxyType);
                // If proxy URL contains user:pass@, libcurl handles it automatically.
                // Tunnel HTTPS through CONNECT only for actual HTTP proxies.
                // NEVER set HTTPPROXYTUNNEL for SOCKS proxies — even if proxyType
                // was mis-detected, the URL scheme is authoritative (Issue #3).
                if ((proxyType == CURLPROXY_HTTP || proxyType == CURLPROXY_HTTPS) &&
                    proxyUrl.find("socks") == std::string::npos)
                    api().easy_setopt(c, CURLOPT_HTTPPROXYTUNNEL, 1L);
            }
        }

        HttpResponse execute(const HttpRequest &req)
        {
            std::lock_guard lock(mutex);
            HttpResponse resp;

            if (!curl)
            {
                resp.error = "CURL not initialized";
                return resp;
            }
            if (abortCheck && abortCheck())
            {
                resp.error = "Aborted (stopping)";
                return resp;
            }

            auto &a = api();
            const bool impersonating = a.impersonating();

            a.easy_reset(curl);
            applyImpersonation(curl);
            installAbortCheck(curl, &abortCheck);

            // URL
            a.easy_setopt(curl, CURLOPT_URL, req.url.c_str());

            // Method
            if (req.method == "POST")
            {
                a.easy_setopt(curl, CURLOPT_POST, 1L);
                a.easy_setopt(curl, CURLOPT_POSTFIELDS, req.body.c_str());
                a.easy_setopt(curl, CURLOPT_POSTFIELDSIZE, (long)req.body.size());
            }
            else if (req.method == "PUT")
            {
                a.easy_setopt(curl, CURLOPT_CUSTOMREQUEST, "PUT");
                a.easy_setopt(curl, CURLOPT_POSTFIELDS, req.body.c_str());
            }
            else if (req.method == "DELETE")
            {
                a.easy_setopt(curl, CURLOPT_CUSTOMREQUEST, "DELETE");
            }

            // Headers
            struct curl_slist *headerList = nullptr;
            auto mergedHeaders = defaultHeaders;
            for (const auto &[k, v] : req.headers)
                mergedHeaders[k] = v;
            if (!req.contentType.empty())
                mergedHeaders["Content-Type"] = req.contentType;
            addSiteHeaders(req.url, mergedHeaders);

            // While impersonating, the browser profile supplies its own
            // User-Agent together with matching sec-ch-ua hints; overriding
            // it (the default config UA is Firefox) would pair a Chrome
            // handshake with a Firefox UA — exactly the inconsistency bot
            // filters look for.
            std::string ua = req.userAgent.empty() ? defaultUA : req.userAgent;
            if (!ua.empty() && !impersonating)
                a.easy_setopt(curl, CURLOPT_USERAGENT, ua.c_str());

            for (const auto &[k, v] : mergedHeaders)
            {
                std::string h = k + ": " + v;
                headerList = a.slist_append(headerList, h.c_str());
            }
            if (headerList)
                a.easy_setopt(curl, CURLOPT_HTTPHEADER, headerList);

            // Cookies
            if (!req.cookieString.empty())
                a.easy_setopt(curl, CURLOPT_COOKIE, req.cookieString.c_str());

            // SSL
            bool ssl = req.verifySsl && verifySsl;
            a.easy_setopt(curl, CURLOPT_SSL_VERIFYPEER, ssl ? 1L : 0L);
            a.easy_setopt(curl, CURLOPT_SSL_VERIFYHOST, ssl ? 2L : 0L);
#ifdef _WIN32
            // Use Windows native certificate store even with OpenSSL backend.
            // Without this, curl can't verify SSL certs (no CA bundle shipped).
            // Also honoured by the BoringSSL build of curl-impersonate.
            a.easy_setopt(curl, CURLOPT_SSL_OPTIONS, (long)CURLSSLOPT_NATIVE_CA);
#endif

            // Proxy
            applyProxy(curl);

            // Timeout
            int timeout = req.timeoutSec > 0 ? req.timeoutSec : defaultTimeout;
            a.easy_setopt(curl, CURLOPT_TIMEOUT, (long)timeout);
            a.easy_setopt(curl, CURLOPT_CONNECTTIMEOUT, (long)std::min(timeout, 15));

            // Redirects
            a.easy_setopt(curl, CURLOPT_FOLLOWLOCATION, req.followRedirects ? 1L : 0L);
            a.easy_setopt(curl, CURLOPT_MAXREDIRS, 10L);

            // Response callbacks
            std::string responseBody;
            std::map<std::string, std::string> responseHeaders;

            a.easy_setopt(curl, CURLOPT_WRITEFUNCTION, writeStringCallback);
            a.easy_setopt(curl, CURLOPT_WRITEDATA, &responseBody);
            a.easy_setopt(curl, CURLOPT_HEADERFUNCTION, headerCallback);
            a.easy_setopt(curl, CURLOPT_HEADERDATA, &responseHeaders);

            // Accept encoding.  MUST always be set: it is what makes curl
            // *decode* the body.  The browser profile only adds the raw
            // Accept-Encoding header, so without this every gzip/br reply
            // arrived compressed (JSON parse error on 0x1F).  While
            // impersonating, pass Chrome's exact list so the header bytes
            // stay identical to the browser's.
            a.easy_setopt(curl, CURLOPT_ACCEPT_ENCODING,
                          impersonating ? "gzip, deflate, br, zstd" : "");

            // Execute
            CURLcode res = a.easy_perform(curl);

            if (res != CURLE_OK)
            {
                resp.error = a.easy_strerror(res);
                spdlog::debug("HTTP request failed: {} - {}", req.url, resp.error);
            }
            else
            {
                a.easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &resp.statusCode);
                double totalTime = 0;
                a.easy_getinfo(curl, CURLINFO_TOTAL_TIME, &totalTime);
                resp.totalTimeSec = totalTime;
            }

            resp.body = std::move(responseBody);
            resp.headers = std::move(responseHeaders);

            if (headerList)
                a.slist_free_all(headerList);

            return resp;
        }
    };

    // ─────────────────────────────────────────────────────────────────
    // HttpClient public API
    // ─────────────────────────────────────────────────────────────────
    HttpClient::HttpClient() : impl_(std::make_unique<Impl>()) {}
    HttpClient::~HttpClient() = default;
    HttpClient::HttpClient(HttpClient &&) noexcept = default;
    HttpClient &HttpClient::operator=(HttpClient &&) noexcept = default;

    void HttpClient::setDefaultUserAgent(const std::string &ua) { impl_->defaultUA = ua; }
    void HttpClient::setDefaultTimeout(int seconds) { impl_->defaultTimeout = seconds; }
    void HttpClient::setVerifySsl(bool verify) { impl_->verifySsl = verify; }
    void HttpClient::setDefaultHeaders(const std::map<std::string, std::string> &headers)
    {
        impl_->defaultHeaders = headers;
    }

    void HttpClient::setAbortCheck(std::function<bool()> check)
    {
        std::lock_guard lock(impl_->mutex); // execute() holds it while a request runs
        impl_->abortCheck = std::move(check);
    }

    void HttpClient::setProxy(const std::string &proxyUrl, ProxyType proxyType)
    {
        impl_->proxyUrl = proxyUrl;
        impl_->proxyType = proxyTypeToCurlType(proxyType);
    }

    void HttpClient::setProxy(const ProxyEntry &proxy)
    {
        impl_->proxyUrl = proxy.url;
        impl_->proxyType = proxyTypeToCurlType(proxy.type);
    }

    void HttpClient::clearProxy()
    {
        impl_->proxyUrl.clear();
        impl_->proxyType = 0;
    }

    std::string HttpClient::currentProxyUrl() const
    {
        return impl_->proxyUrl;
    }

    HttpResponse HttpClient::get(const std::string &url, int timeoutSec)
    {
        HttpRequest req;
        req.url = url;
        req.timeoutSec = timeoutSec;
        return execute(req);
    }

    HttpResponse HttpClient::get(const HttpRequest &req)
    {
        HttpRequest r = req;
        r.method = "GET";
        return execute(r);
    }

    HttpResponse HttpClient::post(const std::string &url, const std::string &body,
                                  const std::string &contentType, int timeoutSec)
    {
        HttpRequest req;
        req.url = url;
        req.method = "POST";
        req.body = body;
        req.contentType = contentType;
        req.timeoutSec = timeoutSec;
        return execute(req);
    }

    HttpResponse HttpClient::post(const HttpRequest &req, const std::string &body)
    {
        HttpRequest r = req;
        r.method = "POST";
        r.body = body;
        if (r.contentType.empty())
            r.contentType = "application/x-www-form-urlencoded";
        return execute(r);
    }

    HttpResponse HttpClient::postJson(const std::string &url, const std::string &jsonBody,
                                      int timeoutSec)
    {
        return post(url, jsonBody, "application/json", timeoutSec);
    }

    HttpResponse HttpClient::execute(const HttpRequest &req)
    {
        return impl_->execute(req);
    }

    bool HttpClient::downloadToFile(const std::string &url, const std::string &filePath,
                                    int timeoutSec)
    {
        // Use a DEDICATED curl handle so we don't block all other HTTP
        // requests on this client for the entire download duration.
        auto &a = api();
        CURL *dlCurl = a.easy_init();
        if (!dlCurl)
            return false;
        applyImpersonation(dlCurl);

        a.easy_setopt(dlCurl, CURLOPT_URL, url.c_str());
        a.easy_setopt(dlCurl, CURLOPT_TIMEOUT, (long)timeoutSec);
        a.easy_setopt(dlCurl, CURLOPT_CONNECTTIMEOUT, (long)std::min(timeoutSec, 15));
        a.easy_setopt(dlCurl, CURLOPT_FOLLOWLOCATION, 1L);
        if (a.impersonating()) // decode what the browser profile asked for
            a.easy_setopt(dlCurl, CURLOPT_ACCEPT_ENCODING, "gzip, deflate, br, zstd");

        if (!impl_->defaultUA.empty() && !a.impersonating())
            a.easy_setopt(dlCurl, CURLOPT_USERAGENT, impl_->defaultUA.c_str());

        // Same per-host Origin/Referer rules as execute()
        std::map<std::string, std::string> siteHeaders;
        addSiteHeaders(url, siteHeaders);
        struct curl_slist *headerList = nullptr;
        for (const auto &[k, v] : siteHeaders)
            headerList = a.slist_append(headerList, (k + ": " + v).c_str());
        if (headerList)
            a.easy_setopt(dlCurl, CURLOPT_HTTPHEADER, headerList);

        bool ssl = impl_->verifySsl;
        a.easy_setopt(dlCurl, CURLOPT_SSL_VERIFYPEER, ssl ? 1L : 0L);
        a.easy_setopt(dlCurl, CURLOPT_SSL_VERIFYHOST, ssl ? 2L : 0L);
#ifdef _WIN32
        a.easy_setopt(dlCurl, CURLOPT_SSL_OPTIONS, (long)CURLSSLOPT_NATIVE_CA);
#endif

        // Proxy — read under lock, apply without lock
        {
            std::lock_guard lock(impl_->mutex);
            if (!impl_->proxyUrl.empty())
            {
                a.easy_setopt(dlCurl, CURLOPT_PROXY, impl_->proxyUrl.c_str());
                a.easy_setopt(dlCurl, CURLOPT_PROXYTYPE, impl_->proxyType);
                if ((impl_->proxyType == CURLPROXY_HTTP || impl_->proxyType == CURLPROXY_HTTPS) &&
                    impl_->proxyUrl.find("socks") == std::string::npos)
                    a.easy_setopt(dlCurl, CURLOPT_HTTPPROXYTUNNEL, 1L);
            }
        }

        std::ofstream file(filePath, std::ios::binary);
        if (!file)
        {
            if (headerList)
                a.slist_free_all(headerList);
            a.easy_cleanup(dlCurl);
            return false;
        }

        // Same abort hook as execute(); copied so the setter can't race us
        std::function<bool()> abortCheck;
        {
            std::lock_guard lock(impl_->mutex);
            abortCheck = impl_->abortCheck;
        }
        installAbortCheck(dlCurl, &abortCheck);

        a.easy_setopt(dlCurl, CURLOPT_WRITEFUNCTION, writeFileCallback);
        a.easy_setopt(dlCurl, CURLOPT_WRITEDATA, &file);

        CURLcode res = a.easy_perform(dlCurl);
        file.close();
        a.easy_cleanup(dlCurl);
        if (headerList)
            a.slist_free_all(headerList);

        if (res != CURLE_OK)
        {
            std::filesystem::remove(filePath);
            return false;
        }
        return true;
    }

    std::optional<std::string> HttpClient::fetchText(const std::string &url, int timeoutSec)
    {
        auto resp = get(url, timeoutSec);
        if (resp.ok())
            return resp.body;
        return std::nullopt;
    }

    std::string HttpClient::getCookiesForUrl(const std::string & /*url*/) const
    {
        // TODO: implement cookie jar
        return "";
    }

    // ─────────────────────────────────────────────────────────────────
    // RateLimiter
    // ─────────────────────────────────────────────────────────────────
    RateLimiter::RateLimiter(int maxRequests, double perSeconds,
                             double backoffMin, double backoffMax)
        : maxTokens_(maxRequests), refillRate_(maxRequests / perSeconds), tokens_(maxRequests), backoffMin_(backoffMin), backoffMax_(backoffMax), currentBackoff_(backoffMin), lastRefill_(std::chrono::steady_clock::now())
    {
    }

    void RateLimiter::acquire()
    {
        int waitMs = 0;
        {
            std::lock_guard lock(mutex_);

            auto now = std::chrono::steady_clock::now();
            double elapsed = std::chrono::duration<double>(now - lastRefill_).count();
            tokens_ = std::min(static_cast<double>(maxTokens_), tokens_ + elapsed * refillRate_);
            lastRefill_ = now;

            if (tokens_ < 1.0)
            {
                double waitSec = (1.0 - tokens_) / refillRate_;
                waitMs = static_cast<int>(waitSec * 1000);
                tokens_ = 0;
            }
            else
            {
                tokens_ -= 1.0;
            }
        }
        // Sleep OUTSIDE the lock so other threads aren't blocked
        if (waitMs > 0)
            std::this_thread::sleep_for(std::chrono::milliseconds(waitMs));
    }

    void RateLimiter::reportError()
    {
        int waitMs = 0;
        {
            std::lock_guard lock(mutex_);
            currentBackoff_ = std::min(currentBackoff_ * 2.0, backoffMax_);
            waitMs = static_cast<int>(currentBackoff_ * 1000);
        }
        // Sleep OUTSIDE the lock
        if (waitMs > 0)
            std::this_thread::sleep_for(std::chrono::milliseconds(waitMs));
    }

    void RateLimiter::reportSuccess()
    {
        std::lock_guard lock(mutex_);
        currentBackoff_ = backoffMin_;
    }

    // ─────────────────────────────────────────────────────────────────
    // Global init / URL encode
    // ─────────────────────────────────────────────────────────────────
    void HttpClient::globalInit()
    {
        // The bundled libcurl is still linked (and used when impersonation
        // is unavailable), so always initialise it; then the loaded one.
        curl_global_init(CURL_GLOBAL_ALL);
        auto &a = api();
        if (a.impersonating())
        {
            a.global_init(CURL_GLOBAL_ALL);
            spdlog::info("HTTP: browser TLS impersonation active ({}, {})", a.target, a.libPath);
        }
        else
        {
            spdlog::warn("HTTP: libcurl-impersonate not loaded — using bundled libcurl. "
                         "Chaturbate's CDN rejects non-browser TLS (403 'w3: Forbidden'); "
                         "place libcurl-impersonate next to the executable to record CB.");
        }
    }

    void HttpClient::globalCleanup()
    {
        auto &a = api();
        if (a.impersonating())
            a.global_cleanup();
        curl_global_cleanup();
    }

    std::string HttpClient::urlEncode(const std::string &value)
    {
        auto &a = api();
        CURL *curl = a.easy_init();
        if (!curl)
            return value;
        char *encoded = a.easy_escape(curl, value.c_str(), (int)value.size());
        std::string result = encoded ? encoded : value;
        if (encoded)
            a.free_(encoded);
        a.easy_cleanup(curl);
        return result;
    }

} // namespace sm

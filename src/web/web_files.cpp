// ─────────────────────────────────────────────────────────────────
// StreaMonitor C++ — Web API: recording file management
//   GET  /api/files/roots              folders in downloads/ and unprocessed/
//   GET  /api/files?root=&folder=      files of one folder
//   POST /api/files/delete             {root, folder, files:[...]}
//   POST /api/files/move               {root, folder} | {all:true}  → unprocessed
//   POST /api/files/merge              {root, folder, files:[...]|all, output?, deleteSources?}
//   GET  /api/files/jobs[/{id}]        merge job status
// Paths are never taken from the client as-is: a root must be one of the
// known roots and folder / file names must be plain names.
// ─────────────────────────────────────────────────────────────────

#include "web/web_server.h"
#include <nlohmann/json.hpp>
#include <spdlog/spdlog.h>
#include <filesystem>
#include <fstream>
#include <algorithm>
#include <atomic>
#include <chrono>
#include <ctime>
#include <iomanip>
#include <map>
#include <mutex>
#include <sstream>
#include <thread>
#include <vector>

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#else
#include <cstdio>
#endif

using json = nlohmann::json;
namespace fs = std::filesystem;

namespace sm
{
    namespace
    {
        void reply(H2Response &res, const json &j, int status = 200)
        {
            res.set_content(j.dump(), "application/json");
            res.status = status;
        }
        void fail(H2Response &res, const std::string &msg, int status = 400)
        {
            reply(res, json{{"error", msg}}, status);
        }

        bool plainName(const std::string &s)
        {
            if (s.empty() || s == "." || s == ".." || s.size() > 255)
                return false;
            return s.find_first_of("/\\") == std::string::npos && s.find("..") == std::string::npos;
        }

        bool isVideo(const fs::path &p)
        {
            std::string e = p.extension().string();
            std::transform(e.begin(), e.end(), e.begin(), ::tolower);
            return e == ".mkv" || e == ".mp4" || e == ".ts" || e == ".m4v" || e == ".mov" || e == ".webm";
        }

        int64_t mtimeMs(const fs::path &p)
        {
            std::error_code ec;
            auto t = fs::last_write_time(p, ec);
            if (ec)
                return 0;
            // file_time_type → system clock (good enough for display)
            auto sys = std::chrono::time_point_cast<std::chrono::milliseconds>(
                t - fs::file_time_type::clock::now() + std::chrono::system_clock::now());
            return sys.time_since_epoch().count();
        }

        std::string nowStamp()
        {
            auto t = std::time(nullptr);
            std::tm tm{};
#ifdef _WIN32
            localtime_s(&tm, &t);
#else
            localtime_r(&t, &tm);
#endif
            std::ostringstream os;
            os << std::put_time(&tm, "%Y%m%d-%H%M%S");
            return os.str();
        }

        // ── merge jobs ─────────────────────────────────────────────
        struct MergeJob
        {
            std::string id;
            std::string kind = "merge"; // merge | process (StripHelper)
            std::string folder;
            std::string output;
            std::vector<std::string> inputs;
            std::string state = "queued"; // queued | running | done | failed
            std::string message;
            std::string logTail;
            int64_t outputBytes = 0;
            int64_t startedAt = 0;
            int64_t finishedAt = 0;
        };
        std::mutex g_jobsMutex;
        std::map<std::string, MergeJob> g_jobs;
        std::atomic<int> g_jobSeq{0};

        json jobToJson(const MergeJob &j)
        {
            return {
                {"id", j.id}, {"kind", j.kind}, {"folder", j.folder}, {"output", j.output}, {"inputs", j.inputs},
                {"state", j.state}, {"message", j.message}, {"log", j.logTail},
                {"outputBytes", j.outputBytes}, {"startedAt", j.startedAt}, {"finishedAt", j.finishedAt}};
        }

        // StripHelper.exe: next to this executable, in tools/, in the working
        // directory, or wherever STRMNTR_STRIPHELPER points.
        fs::path findStripHelper()
        {
            std::error_code ec;
            std::vector<fs::path> cands;
            if (const char *env = std::getenv("STRMNTR_STRIPHELPER"))
                cands.emplace_back(env);
#ifdef _WIN32
            char buf[MAX_PATH];
            if (GetModuleFileNameA(nullptr, buf, MAX_PATH) > 0)
            {
                fs::path exeDir = fs::path(buf).parent_path();
                cands.push_back(exeDir / "StripHelper.exe");
                cands.push_back(exeDir / "tools" / "StripHelper.exe");
                cands.push_back(exeDir / "tools" / "StripHelper" / "StripHelper.exe");
            }
#endif
            cands.push_back(fs::current_path(ec) / "StripHelper.exe");
            cands.push_back(fs::current_path(ec) / "tools" / "StripHelper.exe");
            for (const auto &c : cands)
                if (!c.empty() && fs::is_regular_file(c, ec))
                    return c;
            return {};
        }

        // Run a command without a console window, capturing its output tail.
        int runCapture(const std::vector<std::string> &args, std::string &tail)
        {
#ifdef _WIN32
            std::string cmd;
            for (const auto &a : args)
            {
                if (!cmd.empty())
                    cmd += ' ';
                if (a.find_first_of(" \t\"") == std::string::npos && !a.empty())
                {
                    cmd += a;
                    continue;
                }
                cmd += '"';
                for (char ch : a)
                {
                    if (ch == '"')
                        cmd += "\\\"";
                    else
                        cmd += ch;
                }
                cmd += '"';
            }
            SECURITY_ATTRIBUTES sa{};
            sa.nLength = sizeof(sa);
            sa.bInheritHandle = TRUE;
            HANDLE rd = nullptr, wr = nullptr;
            if (!CreatePipe(&rd, &wr, &sa, 0))
                return -1;
            SetHandleInformation(rd, HANDLE_FLAG_INHERIT, 0);
            STARTUPINFOA si{};
            si.cb = sizeof(si);
            si.dwFlags = STARTF_USESTDHANDLES;
            si.hStdOutput = wr;
            si.hStdError = wr;
            PROCESS_INFORMATION pi{};
            std::string cmdLine = cmd;
            BOOL ok = CreateProcessA(nullptr, cmdLine.data(), nullptr, nullptr, TRUE, CREATE_NO_WINDOW, nullptr, nullptr, &si, &pi);
            CloseHandle(wr);
            if (!ok)
            {
                CloseHandle(rd);
                return -1;
            }
            char buf[4096];
            DWORD n = 0;
            while (ReadFile(rd, buf, sizeof(buf), &n, nullptr) && n > 0)
            {
                tail.append(buf, n);
                if (tail.size() > 4000)
                    tail.erase(0, tail.size() - 4000);
            }
            CloseHandle(rd);
            WaitForSingleObject(pi.hProcess, INFINITE);
            DWORD code = 1;
            GetExitCodeProcess(pi.hProcess, &code);
            CloseHandle(pi.hProcess);
            CloseHandle(pi.hThread);
            return static_cast<int>(code);
#else
            std::string cmd;
            for (const auto &a : args)
            {
                if (!cmd.empty())
                    cmd += ' ';
                cmd += '\'';
                for (char ch : a)
                    cmd += (ch == '\'') ? std::string("'\\''") : std::string(1, ch);
                cmd += '\'';
            }
            cmd += " 2>&1";
            FILE *p = popen(cmd.c_str(), "r");
            if (!p)
                return -1;
            char buf[4096];
            size_t n;
            while ((n = fread(buf, 1, sizeof(buf), p)) > 0)
            {
                tail.append(buf, n);
                if (tail.size() > 4000)
                    tail.erase(0, tail.size() - 4000);
            }
            return pclose(p);
#endif
        }
    } // namespace

    void WebServer::setupFileRoutes()
    {
        // Known roots: downloads/, and every "unprocessed*" folder next to or
        // inside it (people keep several: unprocessed, unprocessed-1, unprocessed-2 …).
        auto roots = [this]() -> std::vector<std::pair<std::string, fs::path>>
        {
            std::error_code ec;
            std::vector<std::pair<std::string, fs::path>> out;
            fs::path dl = fs::absolute(config_.downloadsDir, ec);
            out.push_back({"downloads", dl});
            auto scan = [&](const fs::path &parent)
            {
                if (!fs::is_directory(parent, ec)) return;
                std::vector<fs::path> found;
                for (const auto &e : fs::directory_iterator(parent, ec))
                {
                    if (!e.is_directory(ec)) continue;
                    std::string n = e.path().filename().string();
                    std::transform(n.begin(), n.end(), n.begin(), ::tolower);
                    if (n.rfind("unprocessed", 0) == 0) found.push_back(fs::absolute(e.path(), ec));
                }
                std::sort(found.begin(), found.end());
                for (const auto &f : found)
                    if (std::none_of(out.begin(), out.end(), [&](const auto &r) { return r.second.lexically_normal() == f.lexically_normal(); }))
                        out.push_back({"unprocessed", f});
            };
            scan(dl.parent_path());
            scan(dl);
            return out;
        };
        auto resolveRoot = [roots](const std::string &rootPath) -> fs::path
        {
            std::error_code ec;
            fs::path want = fs::absolute(fs::path(rootPath), ec).lexically_normal();
            for (const auto &[kind, p] : roots())
                if (p.lexically_normal() == want)
                    return p;
            return {};
        };
        // folder name → bot owning it (if any)
        auto botFor = [this](const std::string &folder) -> std::optional<BotState>
        {
            for (const auto &st : manager_.getAllStates())
                if (buildFolderName(config_.folderFormat, st.username, st.siteSlug) == folder)
                    return st;
            return std::nullopt;
        };

        // ── GET /api/files/roots ───────────────────────────────────
        server_->Get("^/api/files/roots$", [this, roots, botFor](const H2Request &req, H2Response &res)
                     {
            if (!checkAuth(req, res)) return;
            std::error_code ec;
            json rootsJ = json::array(), folders = json::array();
            for (const auto &[kind, root] : roots())
            {
                rootsJ.push_back({{"kind", kind}, {"path", root.string()}, {"exists", fs::exists(root, ec)}});
                if (!fs::exists(root, ec)) continue;
                for (const auto &entry : fs::directory_iterator(root, ec))
                {
                    if (!entry.is_directory(ec)) continue;
                    int files = 0; int64_t bytes = 0, newest = 0;
                    for (const auto &f : fs::recursive_directory_iterator(entry.path(), ec))
                    {
                        if (!f.is_regular_file(ec)) continue;
                        files++; bytes += static_cast<int64_t>(f.file_size(ec));
                        newest = std::max(newest, mtimeMs(f.path()));
                    }
                    std::string name = entry.path().filename().string();
                    auto bot = botFor(name);
                    json j = {{"root", root.string()}, {"kind", kind}, {"name", name}, {"files", files}, {"bytes", bytes}, {"newest", newest}};
                    if (bot) j["bot"] = {{"username", bot->username}, {"site", bot->siteSlug}, {"recording", bot->recording}, {"running", bot->running}};
                    folders.push_back(j);
                }
            }
            reply(res, {{"roots", rootsJ}, {"folders", folders}}); });

        // ── GET /api/files?root=&folder= ───────────────────────────
        server_->Get("^/api/files$", [this, resolveRoot, botFor](const H2Request &req, H2Response &res)
                     {
            if (!checkAuth(req, res)) return;
            auto rit = req.params.find("root"), fit = req.params.find("folder");
            if (rit == req.params.end() || fit == req.params.end() || !plainName(fit->second)) return fail(res, "root and folder are required");
            fs::path root = resolveRoot(rit->second);
            if (root.empty()) return fail(res, "Unknown root", 404);
            fs::path dir = root / fit->second;
            std::error_code ec;
            if (!fs::is_directory(dir, ec)) return fail(res, "Folder not found", 404);
            json files = json::array();
            for (const auto &f : fs::recursive_directory_iterator(dir, ec))
            {
                if (!f.is_regular_file(ec)) continue;
                files.push_back({{"name", fs::relative(f.path(), dir, ec).generic_string()}, {"bytes", static_cast<int64_t>(f.file_size(ec))},
                                 {"mtime", mtimeMs(f.path())}, {"video", isVideo(f.path())}});
            }
            std::sort(files.begin(), files.end(), [](const json &a, const json &b) { return a["mtime"].get<int64_t>() > b["mtime"].get<int64_t>(); });
            json j = {{"root", root.string()}, {"folder", fit->second}, {"files", files}};
            if (auto bot = botFor(fit->second)) j["bot"] = {{"username", bot->username}, {"site", bot->siteSlug}, {"recording", bot->recording}};
            reply(res, j); });

        // ── POST /api/files/delete ─────────────────────────────────
        server_->Post("^/api/files/delete$", [this, resolveRoot, botFor](const H2Request &req, H2Response &res)
                      {
            if (!checkAuth(req, res)) return;
            json body; try { body = json::parse(req.body); } catch (...) { return fail(res, "Invalid JSON"); }
            std::string folder = body.value("folder", "");
            if (!plainName(folder)) return fail(res, "Bad folder name");
            fs::path root = resolveRoot(body.value("root", ""));
            if (root.empty()) return fail(res, "Unknown root", 404);
            fs::path dir = root / folder;
            std::error_code ec;
            if (!fs::is_directory(dir, ec)) return fail(res, "Folder not found", 404);
            // a file being written right now is left alone
            std::string busyFile;
            if (auto bot = botFor(folder); bot && bot->recording)
            {
                int64_t newest = 0;
                for (const auto &f : fs::recursive_directory_iterator(dir, ec))
                    if (f.is_regular_file(ec) && mtimeMs(f.path()) > newest) { newest = mtimeMs(f.path()); busyFile = fs::relative(f.path(), dir, ec).generic_string(); }
            }
            json deleted = json::array(), skipped = json::array();
            int64_t freed = 0;
            for (const auto &item : body.value("files", json::array()))
            {
                if (!item.is_string()) continue;
                std::string rel = item.get<std::string>();
                if (rel.empty() || rel.find("..") != std::string::npos || rel.front() == '/' || rel.front() == '\\') { skipped.push_back({{"name", rel}, {"reason", "bad name"}}); continue; }
                fs::path p = (dir / fs::path(rel)).lexically_normal();
                if (p.string().rfind(dir.lexically_normal().string(), 0) != 0 || !fs::is_regular_file(p, ec)) { skipped.push_back({{"name", rel}, {"reason", "not found"}}); continue; }
                if (rel == busyFile) { skipped.push_back({{"name", rel}, {"reason", "being recorded"}}); continue; }
                int64_t sz = static_cast<int64_t>(fs::file_size(p, ec));
                if (fs::remove(p, ec)) { freed += sz; deleted.push_back(rel); }
                else skipped.push_back({{"name", rel}, {"reason", ec.message()}});
            }
            spdlog::info("Web: deleted {} file(s) in {} ({} bytes)", deleted.size(), folder, freed);
            reply(res, {{"success", true}, {"deleted", deleted}, {"skipped", skipped}, {"freedBytes", freed}}); });

        // ── POST /api/files/move ───────────────────────────────────
        server_->Post("^/api/files/move$", [this, resolveRoot, botFor, roots](const H2Request &req, H2Response &res)
                      {
            if (!checkAuth(req, res)) return;
            json body; try { body = json::parse(req.body); } catch (...) { return fail(res, "Invalid JSON"); }
            if (body.value("all", false))
            {
                auto r = manager_.moveAllFilesToUnprocessed();
                return reply(res, {{"success", r.success}, {"message", r.message}}, r.success ? 200 : 400);
            }
            std::string folder = body.value("folder", "");
            if (!plainName(folder)) return fail(res, "Bad folder name");
            if (auto bot = botFor(folder))
            {
                auto r = manager_.moveFilesToUnprocessed(bot->username, bot->siteSlug);
                return reply(res, {{"success", r.success}, {"message", r.message}}, r.success ? 200 : 400);
            }
            // a folder without a bot: move it by hand into the primary unprocessed dir
            fs::path root = resolveRoot(body.value("root", ""));
            if (root.empty()) return fail(res, "Unknown root", 404);
            std::error_code ec;
            fs::path src = root / folder;
            if (!fs::is_directory(src, ec)) return fail(res, "Folder not found", 404);
            // into the last existing unprocessed* root (unprocessed-2 wins over unprocessed-1), else ../unprocessed
            fs::path unprocessed;
            for (const auto &[kind, p] : roots()) if (kind == "unprocessed") unprocessed = p;
            if (unprocessed.empty()) unprocessed = fs::absolute(config_.downloadsDir, ec).parent_path() / "unprocessed";
            fs::create_directories(unprocessed, ec);
            fs::path dest = unprocessed / folder;
            if (dest.lexically_normal() == src.lexically_normal()) return fail(res, "Already in unprocessed");
            if (!fs::exists(dest, ec)) { fs::rename(src, dest, ec); if (ec) return fail(res, "Move failed: " + ec.message(), 500); }
            else
            {
                int moved = 0;
                for (const auto &f : fs::directory_iterator(src, ec))
                {
                    if (!f.is_regular_file(ec)) continue;
                    fs::path to = dest / f.path().filename();
                    for (int n = 1; fs::exists(to, ec); n++) to = dest / (f.path().stem().string() + "_" + std::to_string(n) + f.path().extension().string());
                    fs::rename(f.path(), to, ec); if (!ec) moved++;
                }
                fs::remove(src, ec);
            }
            reply(res, {{"success", true}, {"message", "Moved to " + dest.string()}}); });

        // ── POST /api/files/merge ──────────────────────────────────
        server_->Post("^/api/files/merge$", [this, resolveRoot, botFor](const H2Request &req, H2Response &res)
                      {
            if (!checkAuth(req, res)) return;
            json body; try { body = json::parse(req.body); } catch (...) { return fail(res, "Invalid JSON"); }
            std::string folder = body.value("folder", "");
            if (!plainName(folder)) return fail(res, "Bad folder name");
            fs::path root = resolveRoot(body.value("root", ""));
            if (root.empty()) return fail(res, "Unknown root", 404);
            fs::path dir = root / folder;
            std::error_code ec;
            if (!fs::is_directory(dir, ec)) return fail(res, "Folder not found", 404);

            // inputs: given list, or every video in the folder, oldest first
            std::vector<fs::path> inputs;
            if (body.contains("files") && body["files"].is_array() && !body["files"].empty())
            {
                for (const auto &item : body["files"])
                {
                    if (!item.is_string()) continue;
                    std::string rel = item.get<std::string>();
                    if (rel.find("..") != std::string::npos) continue;
                    fs::path p = (dir / fs::path(rel)).lexically_normal();
                    if (fs::is_regular_file(p, ec) && isVideo(p)) inputs.push_back(p);
                }
            }
            else
            {
                for (const auto &f : fs::directory_iterator(dir, ec))
                    if (f.is_regular_file(ec) && isVideo(f.path()) && f.path().filename().string().find("_merged_") == std::string::npos) inputs.push_back(f.path());
                std::sort(inputs.begin(), inputs.end(), [](const fs::path &a, const fs::path &b) { return mtimeMs(a) < mtimeMs(b); });
            }
            if (inputs.size() < 2) return fail(res, "Need at least two video files to merge");
            if (auto bot = botFor(folder); bot && bot->recording)
            {
                // never merge the file still being written
                fs::path newest; int64_t t = 0;
                for (const auto &f : fs::directory_iterator(dir, ec)) if (f.is_regular_file(ec) && mtimeMs(f.path()) > t) { t = mtimeMs(f.path()); newest = f.path(); }
                inputs.erase(std::remove(inputs.begin(), inputs.end(), newest), inputs.end());
                if (inputs.size() < 2) return fail(res, "Only the file being recorded is left; stop the recording first");
            }
            std::string ext = inputs.front().extension().string();
            std::string outName = body.value("output", "");
            if (outName.empty() || !plainName(outName)) outName = folder + "_merged_" + nowStamp() + ext;
            if (fs::path(outName).extension().empty()) outName += ext;
            fs::path outPath = dir / outName;
            if (fs::exists(outPath, ec)) return fail(res, "Output already exists: " + outName);
            bool deleteSources = body.value("deleteSources", false);

            MergeJob job;
            job.id = std::to_string(++g_jobSeq) + "-" + nowStamp();
            job.folder = folder; job.output = outName;
            for (const auto &p : inputs) job.inputs.push_back(p.filename().string());
            job.startedAt = std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::system_clock::now().time_since_epoch()).count();
            { std::lock_guard lock(g_jobsMutex); g_jobs[job.id] = job; }

            std::string ffmpeg = config_.ffmpegPath.string();
            std::string id = job.id;
            std::thread([ffmpeg, id, dir, inputs, outPath, deleteSources]()
            {
                auto setState = [&](const std::string &st, const std::string &msg, const std::string &log = "")
                {
                    std::lock_guard lock(g_jobsMutex);
                    auto &j = g_jobs[id]; j.state = st; j.message = msg; if (!log.empty()) j.logTail = log;
                    if (st == "done" || st == "failed") j.finishedAt = std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::system_clock::now().time_since_epoch()).count();
                };
                setState("running", "Merging " + std::to_string(inputs.size()) + " files");
                std::error_code ec;
                fs::path list = dir / (".merge-" + id + ".txt");
                {
                    std::ofstream f(list, std::ios::binary);
                    for (const auto &p : inputs)
                    {
                        std::string s = p.string();
                        std::string esc; for (char c : s) { if (c == '\'') esc += "'\\''"; else esc += c; }
                        f << "file '" << esc << "'\n";
                    }
                }
                std::string tail;
                int code = runCapture({ffmpeg, "-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i", list.string(),
                                       "-c", "copy", "-fflags", "+genpts", "-map", "0", outPath.string()}, tail);
                fs::remove(list, ec);
                if (code != 0 || !fs::exists(outPath, ec) || fs::file_size(outPath, ec) == 0)
                {
                    fs::remove(outPath, ec);
                    setState("failed", code == -1 ? "Could not start ffmpeg (" + ffmpeg + ")" : "ffmpeg exited with code " + std::to_string(code), tail);
                    spdlog::warn("Web merge {} failed: {}", id, tail);
                    return;
                }
                { std::lock_guard lock(g_jobsMutex); g_jobs[id].outputBytes = static_cast<int64_t>(fs::file_size(outPath, ec)); }
                int removed = 0;
                if (deleteSources) for (const auto &p : inputs) if (fs::remove(p, ec)) removed++;
                setState("done", "Merged into " + outPath.filename().string() + (deleteSources ? ", " + std::to_string(removed) + " source files removed" : ""), tail);
                spdlog::info("Web merge {} done: {}", id, outPath.string());
            }).detach();
            reply(res, {{"success", true}, {"job", jobToJson(job)}}, 202); });

        // ── POST /api/files/process ────────────────────────────────
        // Runs StripHelper on one folder, or on every unprocessed root: it
        // remuxes, repairs timestamps, merges the clips into one file and
        // writes the thumbnail contact sheet. {root, folder} | {all:true},
        // optional threads, thumbnails, repairPts, deleteTs.
        server_->Post("^/api/files/process$", [this, resolveRoot, roots, botFor](const H2Request &req, H2Response &res)
                      {
            if (!checkAuth(req, res)) return;
            json body; try { body = json::parse(req.body); } catch (...) { return fail(res, "Invalid JSON"); }
            fs::path tool = findStripHelper();
            if (tool.empty()) return fail(res, "StripHelper.exe not found next to StreaMonitor (or set STRMNTR_STRIPHELPER)", 501);
            std::error_code ec;
            std::vector<fs::path> targets;
            std::string label;
            if (body.value("all", false))
            {
                for (const auto &[kind, p] : roots()) if (kind == "unprocessed" && fs::is_directory(p, ec)) targets.push_back(p);
                if (targets.empty()) return fail(res, "No unprocessed folder exists yet", 404);
                label = "all unprocessed";
            }
            else
            {
                std::string folder = body.value("folder", "");
                if (!plainName(folder)) return fail(res, "Bad folder name");
                fs::path root = resolveRoot(body.value("root", ""));
                if (root.empty()) return fail(res, "Unknown root", 404);
                if (!fs::is_directory(root / folder, ec)) return fail(res, "Folder not found", 404);
                if (auto bot = botFor(folder); bot && bot->recording) return fail(res, "This room is being recorded; move it to unprocessed first");
                targets.push_back(root / folder);
                label = folder;
            }
            std::vector<std::string> args = {tool.string(), "--background"};
            int threads = body.value("threads", 0);
            if (threads > 0) { args.push_back("--threads"); args.push_back(std::to_string(std::min(threads, 32))); }
            if (body.contains("thumbnails")) args.push_back(body["thumbnails"].get<bool>() ? "--thumbnails" : "--no-thumbnails");
            if (body.contains("repairPts")) args.push_back(body["repairPts"].get<bool>() ? "--repair-pts" : "--no-repair-pts");
            if (body.contains("deleteTs")) args.push_back(body["deleteTs"].get<bool>() ? "--delete-ts" : "--no-delete-ts");

            MergeJob job;
            job.id = std::to_string(++g_jobSeq) + "-" + nowStamp();
            job.kind = "process"; job.folder = label; job.output = tool.filename().string();
            for (const auto &t : targets) job.inputs.push_back(t.string());
            job.startedAt = std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::system_clock::now().time_since_epoch()).count();
            { std::lock_guard lock(g_jobsMutex); g_jobs[job.id] = job; }
            std::string id = job.id;
            std::thread([args, targets, id]()
            {
                auto setState = [&](const std::string &st, const std::string &msg, const std::string &log = "")
                {
                    std::lock_guard lock(g_jobsMutex);
                    auto &j = g_jobs[id]; j.state = st; j.message = msg; if (!log.empty()) j.logTail = log;
                    if (st == "done" || st == "failed") j.finishedAt = std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::system_clock::now().time_since_epoch()).count();
                };
                int failed = 0; std::string log;
                for (size_t i = 0; i < targets.size(); i++)
                {
                    setState("running", "StripHelper on " + targets[i].filename().string() + " (" + std::to_string(i + 1) + "/" + std::to_string(targets.size()) + ")");
                    std::vector<std::string> a = args; a.push_back(targets[i].string());
                    std::string tail;
                    int code = runCapture(a, tail);
                    log += targets[i].filename().string() + ": exit " + std::to_string(code) + "\n";
                    if (code != 0) failed++;
                }
                setState(failed ? "failed" : "done", failed ? std::to_string(failed) + " of " + std::to_string(targets.size()) + " folder(s) failed" :
                         "StripHelper finished " + std::to_string(targets.size()) + " folder(s)", log);
                spdlog::info("Web process job {} finished ({} failed)", id, failed);
            }).detach();
            reply(res, {{"success", true}, {"job", jobToJson(job)}}, 202); });

        // ── GET /api/files/jobs, /api/files/jobs/{id} ─────────────
        server_->Get("^/api/files/jobs$", [this](const H2Request &req, H2Response &res)
                     {
            if (!checkAuth(req, res)) return;
            json arr = json::array();
            std::lock_guard lock(g_jobsMutex);
            for (const auto &[id, j] : g_jobs) arr.push_back(jobToJson(j));
            reply(res, arr); });
        server_->Get(R"(^/api/files/jobs/([^/]+)$)", [this](const H2Request &req, H2Response &res)
                     {
            if (!checkAuth(req, res)) return;
            std::lock_guard lock(g_jobsMutex);
            auto it = g_jobs.find(req.matches[1]);
            if (it == g_jobs.end()) return fail(res, "Job not found", 404);
            reply(res, jobToJson(it->second)); });
    }

} // namespace sm

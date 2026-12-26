#include "pipe_client.h"
#include "globals.h"
#include <shlwapi.h>
#include <sstream>
#include <vector>

namespace {

constexpr wchar_t kPipeName[] = L"\\\\.\\pipe\\ZimeImePipe";

std::string WideToUtf8(const std::wstring& ws) {
    if (ws.empty()) return {};
    int len = WideCharToMultiByte(CP_UTF8, 0, ws.data(), static_cast<int>(ws.size()), nullptr, 0, nullptr, nullptr);
    if (len <= 0) return {};
    std::string out(len, '\0');
    WideCharToMultiByte(CP_UTF8, 0, ws.data(), static_cast<int>(ws.size()), out.data(), len, nullptr, nullptr);
    return out;
}

std::wstring Utf8ToWide(const std::string& s) {
    if (s.empty()) return {};
    int len = MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), nullptr, 0);
    if (len <= 0) return {};
    std::wstring out(len, L'\0');
    MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), out.data(), len);
    return out;
}

std::string JsonEscape(const std::string& s) {
    std::string out;
    out.reserve(s.size() + 4);
    for (unsigned char c : s) {
        switch (c) {
        case '"':  out += "\\\""; break;
        case '\\': out += "\\\\"; break;
        case '\b': out += "\\b";  break;
        case '\f': out += "\\f";  break;
        case '\n': out += "\\n";  break;
        case '\r': out += "\\r";  break;
        case '\t': out += "\\t";  break;
        default:
            if (c < 0x20) {
                char buf[8];
                wsprintfA(buf, "\\u%04x", c);
                out += buf;
            } else {
                out.push_back(static_cast<char>(c));
            }
            break;
        }
    }
    return out;
}

bool ExtractJsonBool(const std::string& json, const char* key, bool defVal = false) {
    std::string pat = std::string("\"") + key + "\":";
    auto pos = json.find(pat);
    if (pos == std::string::npos) return defVal;
    pos += pat.size();
    while (pos < json.size() && (json[pos] == ' ' || json[pos] == '\t')) ++pos;
    if (json.compare(pos, 4, "true") == 0) return true;
    if (json.compare(pos, 5, "false") == 0) return false;
    return defVal;
}

std::optional<std::string> ExtractJsonString(const std::string& json, const char* key) {
    std::string pat = std::string("\"") + key + "\":";
    auto pos = json.find(pat);
    if (pos == std::string::npos) return std::nullopt;
    pos += pat.size();
    while (pos < json.size() && (json[pos] == ' ' || json[pos] == '\t')) ++pos;
    if (pos >= json.size() || json.compare(pos, 4, "null") == 0) return std::nullopt;
    if (json[pos] != '"') return std::nullopt;
    ++pos;

    std::string out;
    while (pos < json.size()) {
        char c = json[pos++];
        if (c == '"') return out;
        if (c == '\\' && pos < json.size()) {
            char esc = json[pos++];
            switch (esc) {
            case '"':  out.push_back('"');  break;
            case '\\': out.push_back('\\'); break;
            case '/':  out.push_back('/');  break;
            case 'b':  out.push_back('\b'); break;
            case 'f':  out.push_back('\f'); break;
            case 'n':  out.push_back('\n'); break;
            case 'r':  out.push_back('\r'); break;
            case 't':  out.push_back('\t'); break;
            case 'u':
                if (pos + 4 <= json.size()) {
                    unsigned int cp = 0;
                    for (int i = 0; i < 4; ++i) {
                        char h = json[pos++];
                        cp <<= 4;
                        if (h >= '0' && h <= '9') cp |= (h - '0');
                        else if (h >= 'a' && h <= 'f') cp |= (h - 'a' + 10);
                        else if (h >= 'A' && h <= 'F') cp |= (h - 'A' + 10);
                    }
                    // Encode BMP codepoint as UTF-8
                    if (cp < 0x80) {
                        out.push_back(static_cast<char>(cp));
                    } else if (cp < 0x800) {
                        out.push_back(static_cast<char>(0xC0 | (cp >> 6)));
                        out.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
                    } else {
                        out.push_back(static_cast<char>(0xE0 | (cp >> 12)));
                        out.push_back(static_cast<char>(0x80 | ((cp >> 6) & 0x3F)));
                        out.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
                    }
                }
                break;
            default:
                out.push_back(esc);
                break;
            }
        } else {
            out.push_back(c);
        }
    }
    return std::nullopt;
}

ServerReply ParseReply(const std::string& line) {
    ServerReply r;
    if (line.empty()) return r;
    r.ok = true;
    r.eaten = ExtractJsonBool(line, "eaten", false);
    r.composing = ExtractJsonBool(line, "composing", false);
    r.passthrough = ExtractJsonBool(line, "passthrough", false);
    r.wantsCtrlAltCombos = ExtractJsonBool(line, "wants_ctrl_alt_combos", false);
    if (auto pre = ExtractJsonString(line, "preedit")) {
        r.preedit = Utf8ToWide(*pre);
    }
    if (auto com = ExtractJsonString(line, "commit")) {
        r.commit = Utf8ToWide(*com);
    }
    return r;
}

bool WritePipeWithTimeout(HANDLE pipe, const void* data, DWORD len, DWORD timeoutMs) {
    HANDLE ev = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!ev) return false;
    OVERLAPPED ov{};
    ov.hEvent = ev;
    DWORD written = 0;
    BOOL ok = WriteFile(pipe, data, len, &written, &ov);
    if (!ok) {
        if (GetLastError() == ERROR_IO_PENDING) {
            if (WaitForSingleObject(ev, timeoutMs) == WAIT_OBJECT_0) {
                ok = GetOverlappedResult(pipe, &ov, &written, FALSE);
            } else {
                CancelIoEx(pipe, &ov);
                GetOverlappedResult(pipe, &ov, &written, TRUE);
                ok = FALSE;
            }
        }
    }
    CloseHandle(ev);
    return ok != FALSE && written == len;
}

bool ReadPipeWithTimeout(HANDLE pipe, void* buf, DWORD bufSize, DWORD* outRead, DWORD timeoutMs) {
    *outRead = 0;
    HANDLE ev = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!ev) return false;
    OVERLAPPED ov{};
    ov.hEvent = ev;
    DWORD rd = 0;
    BOOL ok = ReadFile(pipe, buf, bufSize, &rd, &ov);
    if (!ok) {
        if (GetLastError() == ERROR_IO_PENDING) {
            if (WaitForSingleObject(ev, timeoutMs) == WAIT_OBJECT_0) {
                ok = GetOverlappedResult(pipe, &ov, &rd, FALSE);
            } else {
                CancelIoEx(pipe, &ov);
                GetOverlappedResult(pipe, &ov, &rd, TRUE);
                ok = FALSE;
            }
        }
    }
    CloseHandle(ev);
    if (ok != FALSE) {
        *outRead = rd;
        return true;
    }
    return false;
}

ULONGLONG g_lastLaunchTick = 0;
bool g_launchSucceeded = false;

} // namespace

ZimePipeClient::~ZimePipeClient() {
    Disconnect();
}

bool ZimePipeClient::WasRecentlyLaunched(ULONGLONG windowMs) {
    if (!g_launchSucceeded || g_lastLaunchTick == 0) {
        return false;
    }
    return (GetTickCount64() - g_lastLaunchTick) < windowMs;
}

void ZimePipeClient::TryLaunchServer() {
    ULONGLONG now = GetTickCount64();
    if (now - g_lastLaunchTick < 4000) {
        return;
    }
    g_lastLaunchTick = now;
    g_launchSucceeded = false;

    wchar_t dllPath[MAX_PATH] = {};
    if (!GetModuleFileNameW(g_hInst, dllPath, MAX_PATH)) {
        return;
    }
    PathRemoveFileSpecW(dllPath);

    std::vector<std::wstring> candidates;
    candidates.push_back(std::wstring(dllPath) + L"\\zime-server.exe");

    // Check HKLM\Software\ZIME\InstallDir written by the installer
    HKEY hZimeKey = nullptr;
    if (RegOpenKeyExW(HKEY_LOCAL_MACHINE, L"Software\\ZIME", 0, KEY_READ, &hZimeKey) == ERROR_SUCCESS && hZimeKey) {
        wchar_t instBuf[MAX_PATH] = {};
        DWORD cb = sizeof(instBuf);
        DWORD ty = 0;
        if (RegQueryValueExW(hZimeKey, L"InstallDir", nullptr, &ty, reinterpret_cast<BYTE*>(instBuf), &cb) == ERROR_SUCCESS &&
            (ty == REG_SZ || ty == REG_EXPAND_SZ) && instBuf[0] != L'\0') {
            std::wstring instDir(instBuf);
            while (!instDir.empty() && (instDir.back() == L'\\' || instDir.back() == L'/')) {
                instDir.pop_back();
            }
            if (!instDir.empty()) {
                candidates.push_back(instDir + L"\\zime-server.exe");
            }
        }
        RegCloseKey(hZimeKey);
    }

    candidates.push_back(std::wstring(dllPath) + L"\\..\\zime-server.exe");
    candidates.push_back(std::wstring(dllPath) + L"\\..\\target\\release\\zime-server.exe");

    for (const auto& exe : candidates) {
        if (GetFileAttributesW(exe.c_str()) != INVALID_FILE_ATTRIBUTES) {
            std::wstring workDir = exe;
            auto slash = workDir.find_last_of(L"\\/");
            if (slash != std::wstring::npos) {
                workDir.resize(slash);
            } else {
                workDir.clear();
            }

            STARTUPINFOW si{};
            si.cb = sizeof(si);
            PROCESS_INFORMATION pi{};
            std::wstring cmd = L"\"" + exe + L"\"";
            if (CreateProcessW(exe.c_str(), cmd.data(), nullptr, nullptr, FALSE,
                               DETACHED_PROCESS | CREATE_NO_WINDOW, nullptr,
                               workDir.empty() ? nullptr : workDir.c_str(), &si, &pi)) {
                g_launchSucceeded = true;
                CloseHandle(pi.hProcess);
                CloseHandle(pi.hThread);
            }
            return;
        }
    }
}

bool ZimePipeClient::Connect(bool autoLaunch) {
    if (m_pipe != INVALID_HANDLE_VALUE) {
        return true;
    }
    for (int attempt = 0; attempt < 2; ++attempt) {
        HANDLE h = CreateFileW(
            kPipeName,
            GENERIC_READ | GENERIC_WRITE,
            0,
            nullptr,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            nullptr);
        if (h != INVALID_HANDLE_VALUE) {
            m_pipe = h;
            return true;
        }
        DWORD err = GetLastError();
        if (err == ERROR_PIPE_BUSY) {
            if (WaitNamedPipeW(kPipeName, 60)) {
                continue;
            }
        }
        if (attempt == 0 && autoLaunch) {
            TryLaunchServer();
            // Do NOT Sleep() on the TSF UI thread; return immediately so caller can buffer non-blockingly!
            break;
        } else {
            break;
        }
    }
    return false;
}

void ZimePipeClient::Disconnect() {
    if (m_pipe != INVALID_HANDLE_VALUE) {
        CloseHandle(m_pipe);
        m_pipe = INVALID_HANDLE_VALUE;
    }
}

ServerReply ZimePipeClient::Transact(const std::string& jsonLine, bool autoLaunch) {
    std::string payload = jsonLine + "\n";

    for (int attempt = 0; attempt < 2; ++attempt) {
        if (!Connect(autoLaunch && attempt == 0)) {
            return {};
        }

        constexpr DWORD kPipeTimeoutMs = 1000;
        if (!WritePipeWithTimeout(m_pipe, payload.data(), static_cast<DWORD>(payload.size()), kPipeTimeoutMs)) {
            Disconnect();
            continue;
        }

        std::string resp;
        char buf[1024];
        bool gotLine = false;
        while (true) {
            DWORD rd = 0;
            if (!ReadPipeWithTimeout(m_pipe, buf, sizeof(buf), &rd, kPipeTimeoutMs) || rd == 0) {
                Disconnect();
                break;
            }
            resp.append(buf, rd);
            auto nl = resp.find('\n');
            if (nl != std::string::npos) {
                resp.resize(nl);
                gotLine = true;
                break;
            }
            if (resp.size() > 65536) {
                Disconnect();
                break;
            }
        }

        if (gotLine) {
            return ParseReply(resp);
        }
    }
    return {};
}

ServerReply ZimePipeClient::SendFocusIn(uint64_t sessionId, HWND syncHwnd) {
    std::ostringstream oss;
    oss << "{\"cmd\":\"focus_in\",\"session_id\":" << sessionId
        << ",\"hwnd\":" << reinterpret_cast<uintptr_t>(syncHwnd)
        << ",\"pid\":" << GetCurrentProcessId() << "}";
    return Transact(oss.str(), true);
}

ServerReply ZimePipeClient::SendFocusOut(uint64_t sessionId) {
    std::ostringstream oss;
    oss << "{\"cmd\":\"focus_out\",\"session_id\":" << sessionId << "}";
    return Transact(oss.str(), false);
}

ServerReply ZimePipeClient::SendTestKey(uint64_t sessionId, UINT vk, const std::wstring& ch,
                                        bool shift, bool ctrl, bool alt, bool down, bool repeat) {
    std::ostringstream oss;
    oss << "{\"cmd\":\"test_key\",\"session_id\":" << sessionId
        << ",\"vk\":" << vk
        << ",\"ch\":\"" << JsonEscape(WideToUtf8(ch)) << "\""
        << ",\"shift\":" << (shift ? "true" : "false")
        << ",\"ctrl\":" << (ctrl ? "true" : "false")
        << ",\"alt\":" << (alt ? "true" : "false")
        << ",\"down\":" << (down ? "true" : "false")
        << ",\"repeat\":" << (repeat ? "true" : "false") << "}";
    return Transact(oss.str(), true);
}

ServerReply ZimePipeClient::SendKey(uint64_t sessionId, UINT vk, const std::wstring& ch,
                                    bool shift, bool ctrl, bool alt, bool down, const RECT* caret, bool repeat) {
    std::ostringstream oss;
    oss << "{\"cmd\":\"key\",\"session_id\":" << sessionId
        << ",\"vk\":" << vk
        << ",\"ch\":\"" << JsonEscape(WideToUtf8(ch)) << "\""
        << ",\"shift\":" << (shift ? "true" : "false")
        << ",\"ctrl\":" << (ctrl ? "true" : "false")
        << ",\"alt\":" << (alt ? "true" : "false")
        << ",\"down\":" << (down ? "true" : "false")
        << ",\"repeat\":" << (repeat ? "true" : "false");
    if (caret) {
        int w = caret->right - caret->left;
        int h = caret->bottom - caret->top;
        oss << ",\"caret\":[" << caret->left << "," << caret->top << "," << w << "," << h << "]";
    }
    oss << "}";
    return Transact(oss.str(), true);
}

ServerReply ZimePipeClient::SendUpdateCaret(uint64_t sessionId, const RECT& caret) {
    int w = caret.right - caret.left;
    int h = caret.bottom - caret.top;
    std::ostringstream oss;
    oss << "{\"cmd\":\"update_caret\",\"session_id\":" << sessionId
        << ",\"caret\":[" << caret.left << "," << caret.top << "," << w << "," << h << "]}";
    return Transact(oss.str(), false);
}

ServerReply ZimePipeClient::SendUpdateContext(uint64_t sessionId, const std::wstring& left, const std::wstring& right) {
    std::ostringstream oss;
    oss << "{\"cmd\":\"update_context\",\"session_id\":" << sessionId
        << ",\"left\":\"" << JsonEscape(WideToUtf8(left)) << "\""
        << ",\"right\":\"" << JsonEscape(WideToUtf8(right)) << "\"}";
    return Transact(oss.str(), false);
}

ServerReply ZimePipeClient::SendPollPending(uint64_t sessionId) {
    std::ostringstream oss;
    oss << "{\"cmd\":\"poll_pending\",\"session_id\":" << sessionId << "}";
    return Transact(oss.str(), false);
}

ServerReply ZimePipeClient::SendReset(uint64_t sessionId) {
    std::ostringstream oss;
    oss << "{\"cmd\":\"reset\",\"session_id\":" << sessionId << "}";
    return Transact(oss.str(), false);
}

ServerReply ZimePipeClient::SendMenuAction(const std::string& action) {
    std::ostringstream oss;
    oss << "{\"cmd\":\"menu\",\"action\":\"" << JsonEscape(action) << "\"}";
    return Transact(oss.str(), true);
}

ServerReply ZimePipeClient::SendTogglePassthrough(uint64_t sessionId) {
    std::ostringstream oss;
    oss << "{\"cmd\":\"toggle_passthrough\",\"session_id\":" << sessionId << "}";
    return Transact(oss.str(), true);
}

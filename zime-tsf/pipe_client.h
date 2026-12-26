#pragma once

#include <windows.h>
#include <string>
#include <optional>
#include <cstdint>

struct ServerReply {
    bool ok = false;
    bool eaten = false;
    std::wstring preedit;
    std::optional<std::wstring> commit;
    bool composing = false;
    bool passthrough = false;
    bool wantsCtrlAltCombos = false;
};

class ZimePipeClient {
public:
    ZimePipeClient() = default;
    ~ZimePipeClient();

    ZimePipeClient(const ZimePipeClient&) = delete;
    ZimePipeClient& operator=(const ZimePipeClient&) = delete;

    bool Connect(bool autoLaunch = true);
    void Disconnect();

    ServerReply SendFocusIn(uint64_t sessionId, HWND syncHwnd);
    ServerReply SendFocusOut(uint64_t sessionId);
    ServerReply SendTestKey(uint64_t sessionId, UINT vk, const std::wstring& ch, bool shift, bool ctrl, bool alt, bool down, bool repeat = false);
    ServerReply SendKey(uint64_t sessionId, UINT vk, const std::wstring& ch, bool shift, bool ctrl, bool alt, bool down, const RECT* caret, bool repeat = false);
    ServerReply SendUpdateCaret(uint64_t sessionId, const RECT& caret);
    ServerReply SendUpdateContext(uint64_t sessionId, const std::wstring& left, const std::wstring& right);
    ServerReply SendPollPending(uint64_t sessionId);
    ServerReply SendReset(uint64_t sessionId);
    ServerReply SendMenuAction(const std::string& action);
    ServerReply SendTogglePassthrough(uint64_t sessionId);

    static void TryLaunchServer();
    static bool WasRecentlyLaunched(ULONGLONG windowMs = 6000);

private:
    ServerReply Transact(const std::string& jsonLine, bool autoLaunch = true);

    HANDLE m_pipe = INVALID_HANDLE_VALUE;
};

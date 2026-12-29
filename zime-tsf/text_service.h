#pragma once

#include <windows.h>
#include <msctf.h>
#include <atomic>
#include <cstdint>
#include <string>
#include <vector>

#include "pipe_client.h"

class ZimeLangBarItem;

class ZimeTextService
    : public ITfTextInputProcessorEx
    , public ITfThreadMgrEventSink
    , public ITfKeyEventSink
    , public ITfCompositionSink
    , public ITfDisplayAttributeProvider
    , public ITfCompartmentEventSink
{
public:
    ZimeTextService();
    ~ZimeTextService();

    // IUnknown
    STDMETHODIMP QueryInterface(REFIID riid, void** ppvObj) override;
    STDMETHODIMP_(ULONG) AddRef() override;
    STDMETHODIMP_(ULONG) Release() override;

    // ITfTextInputProcessor
    STDMETHODIMP Activate(ITfThreadMgr* ptim, TfClientId tid) override;
    STDMETHODIMP Deactivate() override;

    // ITfTextInputProcessorEx
    STDMETHODIMP ActivateEx(ITfThreadMgr* ptim, TfClientId tid, DWORD dwFlags) override;

    // ITfThreadMgrEventSink
    STDMETHODIMP OnInitDocumentMgr(ITfDocumentMgr* pdim) override;
    STDMETHODIMP OnUninitDocumentMgr(ITfDocumentMgr* pdim) override;
    STDMETHODIMP OnSetFocus(ITfDocumentMgr* pdimFocus, ITfDocumentMgr* pdimPrevFocus) override;
    STDMETHODIMP OnPushContext(ITfContext* pic) override;
    STDMETHODIMP OnPopContext(ITfContext* pic) override;

    // ITfKeyEventSink
    STDMETHODIMP OnSetFocus(BOOL fForeground) override;
    STDMETHODIMP OnTestKeyDown(ITfContext* pic, WPARAM wParam, LPARAM lParam, BOOL* pfEaten) override;
    STDMETHODIMP OnTestKeyUp(ITfContext* pic, WPARAM wParam, LPARAM lParam, BOOL* pfEaten) override;
    STDMETHODIMP OnKeyDown(ITfContext* pic, WPARAM wParam, LPARAM lParam, BOOL* pfEaten) override;
    STDMETHODIMP OnKeyUp(ITfContext* pic, WPARAM wParam, LPARAM lParam, BOOL* pfEaten) override;
    STDMETHODIMP OnPreservedKey(ITfContext* pic, REFGUID rguid, BOOL* pfEaten) override;

    // ITfCompositionSink
    STDMETHODIMP OnCompositionTerminated(TfEditCookie ecWrite, ITfComposition* pComposition) override;

    // ITfDisplayAttributeProvider
    STDMETHODIMP EnumDisplayAttributeInfo(IEnumTfDisplayAttributeInfo** ppEnum) override;
    STDMETHODIMP GetDisplayAttributeInfo(REFGUID guid, ITfDisplayAttributeInfo** ppInfo) override;

    // ITfCompartmentEventSink
    STDMETHODIMP OnChange(REFGUID rguid) override;

    // Helpers invoked by LangBar or EditSessions
    void TriggerMenuAction(const std::string& action);
    void TogglePassthrough();
    void OnSyncMessage();

    ITfComposition* Composition() const { return m_composition; }
    void SetComposition(ITfComposition* comp);
    TfGuidAtom DisplayAttrAtom() const { return m_displayAttrAtom; }
    uint64_t SessionId() const { return m_sessionId; }
    ZimePipeClient& Pipe() { return m_pipe; }

private:
    bool InitThreadMgrSink();
    void UninitThreadMgrSink();
    bool InitKeyEventSink();
    void UninitKeyEventSink();
    bool InitCompartmentSink();
    void UninitCompartmentSink();
    void SyncDocCompartmentSinks(ITfDocumentMgr* docMgr);
    void UninitDocCompartmentSinks();
    bool InitLangBarItem();
    void UninitLangBarItem();
    bool InitDisplayAttrAtom();
    void CreateSyncWindow();
    void DestroySyncWindow();
    BOOL OnOverlayCopyData(const COPYDATASTRUCT* cds);
    void HideOverlayWindow();
    void DestroyOverlayWindow();
    static LRESULT CALLBACK OverlayWndProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp);

    bool IsDocumentDisabled(ITfDocumentMgr* docMgr) const;
    bool IsKeyboardDisabled(ITfContext* pic) const;
    bool IsPasswordContext(ITfContext* pic) const;
    bool IsKeyboardOpen() const;
    void SetKeyboardOpen(bool open);
    bool IsForegroundInputThread() const;
    bool NotifyFocusIn();
    void EnsureServerFocus();
    void FinalizeInterruptedComposition(ITfContext* ctx, const ServerReply& rep);
    void HandleContextDisabled(bool markLangBarDisabled);

    void ApplyServerReply(ITfContext* pic, const ServerReply& reply);
    void SyncPassthroughState(bool passthrough);
    void SyncDisabledState(bool disabled);
    bool ShouldBufferBootKey(UINT vk, const std::wstring& ch, bool shift) const;
    void FlushBootBuffer(bool commitRawFallback);
    void CancelBootBuffer();
    void OnBootRetryTimer();
    static std::wstring VkToUnicode(UINT vk, LPARAM lParam, bool shift);
    static LRESULT CALLBACK SyncWndProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp);

    struct BufferedBootKey {
        UINT vk = 0;
        std::wstring ch;
        bool shift = false;
        bool ctrl = false;
        bool alt = false;
    };

    std::atomic<LONG> m_ref{ 1 };
    ITfThreadMgr* m_threadMgr = nullptr;
    TfClientId m_clientId = TF_CLIENTID_NULL;
    DWORD m_threadMgrSinkCookie = TF_INVALID_COOKIE;
    DWORD m_compDisabledCookie = TF_INVALID_COOKIE;
    DWORD m_compEmptyCookie = TF_INVALID_COOKIE;
    DWORD m_compOpenCloseCookie = TF_INVALID_COOKIE;
    ITfDocumentMgr* m_sinkDocMgr = nullptr;
    ITfContext* m_sinkContext = nullptr;
    DWORD m_docCompDisabledCookie = TF_INVALID_COOKIE;
    DWORD m_docCompEmptyCookie = TF_INVALID_COOKIE;
    DWORD m_ctxCompDisabledCookie = TF_INVALID_COOKIE;
    DWORD m_ctxCompEmptyCookie = TF_INVALID_COOKIE;
    ZimeLangBarItem* m_langBarItem = nullptr;
    ITfComposition* m_composition = nullptr;
    ITfContext* m_activeContext = nullptr;
    mutable const ITfContext* m_lastQueriedContext = nullptr;
    mutable bool m_lastContextIsPassword = false;
    TfGuidAtom m_displayAttrAtom = TF_INVALID_GUIDATOM;
    HWND m_syncHwnd = nullptr;
    HWND m_overlayHwnd = nullptr;
    DWORD m_overlayBand = 0;
    HWND m_overlayOwner = nullptr;
    uint64_t m_sessionId = 0;
    UINT m_modAloneVk = 0;
    ULONGLONG m_modDownTick = 0;
    bool m_wantsCtrlAltCombos = false;
    bool m_comboEatenInTest = false;
    bool m_hasServerFocus = false;
    bool m_bootBuffering = false;
    ULONGLONG m_bootStartTick = 0;
    std::vector<BufferedBootKey> m_bootKeys;
    std::wstring m_bootPreedit;
    ZimePipeClient m_pipe;
};

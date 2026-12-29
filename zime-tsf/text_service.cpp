#include "text_service.h"
#include "display_attr.h"
#include "globals.h"
#include "langbar.h"

#include <inputscope.h>
#include <shlwapi.h>

#include <memory>
#include <new>

namespace {

constexpr wchar_t kSyncWndClass[] = L"ZimeTsfSyncMsgWndClass";
constexpr UINT_PTR kBootRetryTimerId = 101;
// GUID_PROP_INPUTSCOPE ({1713DD5A-68E7-4A5B-9AF6-592A595C778D}), not exported by uuid.lib in all SDKs.
constexpr GUID kGuidPropInputScope = {
    0x1713dd5a, 0x68e7, 0x4a5b, { 0x9a, 0xf6, 0x59, 0x2a, 0x59, 0x5c, 0x77, 0x8d }
};
std::atomic<uint64_t> g_nextSessionId{ 1 };

bool GetCompartmentDWORD(IUnknown* obj, REFGUID guid, DWORD* outVal) {
    if (!obj || !outVal) return false;
    ITfCompartmentMgr* compMgr = nullptr;
    if (FAILED(obj->QueryInterface(IID_ITfCompartmentMgr, reinterpret_cast<void**>(&compMgr))) || !compMgr) {
        return false;
    }
    ITfCompartment* comp = nullptr;
    bool ok = false;
    if (SUCCEEDED(compMgr->GetCompartment(guid, &comp)) && comp) {
        VARIANT var;
        VariantInit(&var);
        if (SUCCEEDED(comp->GetValue(&var)) && var.vt == VT_I4) {
            *outVal = static_cast<DWORD>(var.lVal);
            ok = true;
        }
        VariantClear(&var);
        comp->Release();
    }
    compMgr->Release();
    return ok;
}

bool SetCompartmentDWORD(IUnknown* obj, TfClientId clientId, REFGUID guid, DWORD val) {
    if (!obj) return false;
    ITfCompartmentMgr* compMgr = nullptr;
    if (FAILED(obj->QueryInterface(IID_ITfCompartmentMgr, reinterpret_cast<void**>(&compMgr))) || !compMgr) {
        return false;
    }
    ITfCompartment* comp = nullptr;
    bool ok = false;
    if (SUCCEEDED(compMgr->GetCompartment(guid, &comp)) && comp) {
        VARIANT var;
        VariantInit(&var);
        var.vt = VT_I4;
        var.lVal = static_cast<LONG>(val);
        ok = SUCCEEDED(comp->SetValue(clientId, &var));
        comp->Release();
    }
    compMgr->Release();
    return ok;
}

bool AdviseCompartmentSink(ITfCompartmentMgr* compMgr, REFGUID guid, ITfCompartmentEventSink* sink, DWORD* outCookie) {
    if (!compMgr || !sink || !outCookie) return false;
    *outCookie = TF_INVALID_COOKIE;
    ITfCompartment* comp = nullptr;
    if (FAILED(compMgr->GetCompartment(guid, &comp)) || !comp) return false;
    ITfSource* src = nullptr;
    bool ok = false;
    if (SUCCEEDED(comp->QueryInterface(IID_ITfSource, reinterpret_cast<void**>(&src))) && src) {
        ok = SUCCEEDED(src->AdviseSink(IID_ITfCompartmentEventSink, sink, outCookie));
        src->Release();
    }
    comp->Release();
    return ok;
}

void UnadviseCompartmentSink(ITfCompartmentMgr* compMgr, REFGUID guid, DWORD* cookie) {
    if (!compMgr || !cookie || *cookie == TF_INVALID_COOKIE) return;
    ITfCompartment* comp = nullptr;
    if (SUCCEEDED(compMgr->GetCompartment(guid, &comp)) && comp) {
        ITfSource* src = nullptr;
        if (SUCCEEDED(comp->QueryInterface(IID_ITfSource, reinterpret_cast<void**>(&src))) && src) {
            src->UnadviseSink(*cookie);
            src->Release();
        }
        comp->Release();
    }
    *cookie = TF_INVALID_COOKIE;
}

bool IsHwndPasswordEdit(HWND hwnd) {
    if (!hwnd || !IsWindow(hwnd)) return false;
    wchar_t cls[64] = {};
    int len = GetClassNameW(hwnd, cls, ARRAYSIZE(cls));
    if (len <= 0) return false;
    // ES_PASSWORD (0x0020) is only defined for EDIT / RichEdit control classes.
    // Other window classes reuse bit 0x0020 (e.g. BS_LEFTTEXT, SS_RIGHTJUST, LBS_OWNERDRAWVARIABLE).
    bool isEditClass = (_wcsicmp(cls, L"Edit") == 0) || (StrStrIW(cls, L"RichEdit") != nullptr);
    if (!isEditClass) return false;
    LONG_PTR style = GetWindowLongPtrW(hwnd, GWL_STYLE);
    return (style & ES_PASSWORD) != 0;
}

bool IsFocusedHwndPassword() {
    HWND hwnd = GetFocus();
    if (!hwnd) {
        GUITHREADINFO gui{};
        gui.cbSize = sizeof(gui);
        if (GetGUIThreadInfo(GetCurrentThreadId(), &gui)) {
            hwnd = gui.hwndFocus;
        }
    }
    return IsHwndPasswordEdit(hwnd);
}

bool IsContextCompartmentDisabled(IUnknown* obj) {
    DWORD val = 0;
    return (GetCompartmentDWORD(obj, GUID_COMPARTMENT_KEYBOARD_DISABLED, &val) && val != 0)
        || (GetCompartmentDWORD(obj, GUID_COMPARTMENT_EMPTYCONTEXT, &val) && val != 0);
}

// Helper: query caret screen rect inside an active edit session and forward to zime-server
void ReportCaretRect(ITfContext* pic, TfEditCookie ec, ITfRange* range, ZimeTextService* svc) {
    if (!pic || !range || !svc) return;
    ITfContextView* view = nullptr;
    if (SUCCEEDED(pic->GetActiveView(&view)) && view) {
        RECT rc{};
        BOOL clipped = FALSE;
        if (SUCCEEDED(view->GetTextExt(ec, range, &rc, &clipped))) {
            if (rc.left != 0 || rc.top != 0 || rc.right != 0 || rc.bottom != 0) {
                svc->Pipe().SendUpdateCaret(svc->SessionId(), rc);
            }
        }
        view->Release();
    }
}

void ApplyDisplayAttr(ITfContext* pic, TfEditCookie ec, ITfRange* range, TfGuidAtom atom) {
    if (!pic || !range || atom == TF_INVALID_GUIDATOM) return;
    ITfProperty* prop = nullptr;
    if (SUCCEEDED(pic->GetProperty(GUID_PROP_ATTRIBUTE, &prop)) && prop) {
        VARIANT var;
        VariantInit(&var);
        var.vt = VT_I4;
        var.lVal = static_cast<LONG>(atom);
        prop->SetValue(ec, range, &var);
        prop->Release();
    }
}

void ClearDisplayAttr(ITfContext* pic, TfEditCookie ec, ITfRange* range) {
    if (!pic || !range) return;
    ITfProperty* prop = nullptr;
    if (SUCCEEDED(pic->GetProperty(GUID_PROP_ATTRIBUTE, &prop)) && prop) {
        prop->Clear(ec, range);
        prop->Release();
    }
}

class BaseEditSession : public ITfEditSession {
public:
    BaseEditSession(ZimeTextService* svc, ITfContext* ctx) : m_svc(svc), m_ctx(ctx) {
        if (m_svc) m_svc->AddRef();
        if (m_ctx) m_ctx->AddRef();
    }
    virtual ~BaseEditSession() {
        if (m_ctx) m_ctx->Release();
        if (m_svc) m_svc->Release();
    }

    STDMETHODIMP QueryInterface(REFIID riid, void** ppvObj) override {
        if (!ppvObj) return E_INVALIDARG;
        *ppvObj = nullptr;
        if (IsEqualIID(riid, IID_IUnknown) || IsEqualIID(riid, IID_ITfEditSession)) {
            *ppvObj = static_cast<ITfEditSession*>(this);
            AddRef();
            return S_OK;
        }
        return E_NOINTERFACE;
    }
    STDMETHODIMP_(ULONG) AddRef() override { return static_cast<ULONG>(m_ref.fetch_add(1) + 1); }
    STDMETHODIMP_(ULONG) Release() override {
        LONG r = m_ref.fetch_sub(1) - 1;
        if (r == 0) delete this;
        return static_cast<ULONG>(r);
    }

protected:
    std::atomic<LONG> m_ref{ 1 };
    ZimeTextService* m_svc = nullptr;
    ITfContext* m_ctx = nullptr;
};

// Update or start inline composition with preedit string
class PreeditEditSession : public BaseEditSession {
public:
    PreeditEditSession(ZimeTextService* svc, ITfContext* ctx, std::wstring preedit)
        : BaseEditSession(svc, ctx), m_preedit(std::move(preedit)) {}

    STDMETHODIMP DoEditSession(TfEditCookie ec) override {
        ITfComposition* comp = m_svc->Composition();
        if (!comp) {
            ITfInsertAtSelection* insertAtSel = nullptr;
            if (FAILED(m_ctx->QueryInterface(IID_ITfInsertAtSelection, reinterpret_cast<void**>(&insertAtSel))) || !insertAtSel) {
                return E_FAIL;
            }
            ITfRange* rangeInsert = nullptr;
            HRESULT hr = insertAtSel->InsertTextAtSelection(ec, TF_IAS_QUERYONLY, nullptr, 0, &rangeInsert);
            insertAtSel->Release();
            if (FAILED(hr) || !rangeInsert) return hr;

            ITfContextComposition* ctxComp = nullptr;
            if (SUCCEEDED(m_ctx->QueryInterface(IID_ITfContextComposition, reinterpret_cast<void**>(&ctxComp))) && ctxComp) {
                ITfComposition* newComp = nullptr;
                hr = ctxComp->StartComposition(ec, rangeInsert, static_cast<ITfCompositionSink*>(m_svc), &newComp);
                ctxComp->Release();
                if (SUCCEEDED(hr) && newComp) {
                    m_svc->SetComposition(newComp);
                    newComp->Release();
                    comp = m_svc->Composition();
                }
            }
            rangeInsert->Release();
        }

        if (!comp) return E_FAIL;

        ITfRange* range = nullptr;
        if (FAILED(comp->GetRange(&range)) || !range) return E_FAIL;

        range->SetText(ec, 0, m_preedit.c_str(), static_cast<LONG>(m_preedit.size()));
        ApplyDisplayAttr(m_ctx, ec, range, m_svc->DisplayAttrAtom());

        // Move caret to end of composition
        ITfRange* endRange = nullptr;
        if (SUCCEEDED(range->Clone(&endRange)) && endRange) {
            endRange->Collapse(ec, TF_ANCHOR_END);
            TF_SELECTION sel{};
            sel.range = endRange;
            sel.style.ase = TF_AE_NONE;
            sel.style.fInterimChar = FALSE;
            m_ctx->SetSelection(ec, 1, &sel);
            ReportCaretRect(m_ctx, ec, range, m_svc);
            endRange->Release();
        }
        range->Release();
        return S_OK;
    }

private:
    std::wstring m_preedit;
};

// Commit text (replaces active composition or inserts at selection) and end composition
class CommitEditSession : public BaseEditSession {
public:
    CommitEditSession(ZimeTextService* svc, ITfContext* ctx, std::wstring text)
        : BaseEditSession(svc, ctx), m_text(std::move(text)) {}

    STDMETHODIMP DoEditSession(TfEditCookie ec) override {
        ITfComposition* comp = m_svc->Composition();
        if (comp) {
            ITfRange* range = nullptr;
            if (SUCCEEDED(comp->GetRange(&range)) && range) {
                ClearDisplayAttr(m_ctx, ec, range);
                range->SetText(ec, 0, m_text.c_str(), static_cast<LONG>(m_text.size()));
                range->Collapse(ec, TF_ANCHOR_END);
                TF_SELECTION sel{};
                sel.range = range;
                sel.style.ase = TF_AE_NONE;
                sel.style.fInterimChar = FALSE;
                m_ctx->SetSelection(ec, 1, &sel);
                range->Release();
            }
            comp->EndComposition(ec);
            m_svc->SetComposition(nullptr);
            return S_OK;
        }

        // No active composition: insert directly at current selection (e.g., direct punctuation or soft keyboard commit)
        if (!m_text.empty()) {
            ITfInsertAtSelection* ins = nullptr;
            if (SUCCEEDED(m_ctx->QueryInterface(IID_ITfInsertAtSelection, reinterpret_cast<void**>(&ins))) && ins) {
                ITfRange* range = nullptr;
                if (SUCCEEDED(ins->InsertTextAtSelection(ec, 0, m_text.c_str(), static_cast<LONG>(m_text.size()), &range)) && range) {
                    range->Collapse(ec, TF_ANCHOR_END);
                    TF_SELECTION sel{};
                    sel.range = range;
                    sel.style.ase = TF_AE_NONE;
                    sel.style.fInterimChar = FALSE;
                    m_ctx->SetSelection(ec, 1, &sel);
                    range->Release();
                }
                ins->Release();
            }
        }
        return S_OK;
    }

private:
    std::wstring m_text;
};

// Cancel composition and clear preedit text
class CancelEditSession : public BaseEditSession {
public:
    CancelEditSession(ZimeTextService* svc, ITfContext* ctx) : BaseEditSession(svc, ctx) {}

    STDMETHODIMP DoEditSession(TfEditCookie ec) override {
        ITfComposition* comp = m_svc->Composition();
        if (!comp) return S_OK;
        ITfRange* range = nullptr;
        if (SUCCEEDED(comp->GetRange(&range)) && range) {
            ClearDisplayAttr(m_ctx, ec, range);
            range->SetText(ec, 0, L"", 0);
            range->Collapse(ec, TF_ANCHOR_START);
            TF_SELECTION sel{};
            sel.range = range;
            sel.style.ase = TF_AE_NONE;
            sel.style.fInterimChar = FALSE;
            m_ctx->SetSelection(ec, 1, &sel);
            range->Release();
        }
        comp->EndComposition(ec);
        m_svc->SetComposition(nullptr);
        return S_OK;
    }
};

// Read-only session to grab caret position AND Phase-2 surrounding text (left/right context)
class CaretQueryEditSession : public BaseEditSession {
public:
    CaretQueryEditSession(ZimeTextService* svc, ITfContext* ctx) : BaseEditSession(svc, ctx) {}

    STDMETHODIMP DoEditSession(TfEditCookie ec) override {
        TF_SELECTION sel{};
        ULONG fetched = 0;
        if (SUCCEEDED(m_ctx->GetSelection(ec, TF_DEFAULT_SELECTION, 1, &sel, &fetched)) && fetched > 0 && sel.range) {
            ReportCaretRect(m_ctx, ec, sel.range, m_svc);

            std::wstring leftCtx;
            std::wstring rightCtx;

            ITfRange* leftRange = nullptr;
            if (SUCCEEDED(sel.range->Clone(&leftRange)) && leftRange) {
                leftRange->Collapse(ec, TF_ANCHOR_START);
                LONG shifted = 0;
                if (SUCCEEDED(leftRange->ShiftStart(ec, -48, &shifted, nullptr)) && shifted < 0) {
                    wchar_t buf[64] = {};
                    ULONG got = 0;
                    if (SUCCEEDED(leftRange->GetText(ec, 0, buf, 48, &got)) && got > 0) {
                        leftCtx.assign(buf, got);
                    }
                }
                leftRange->Release();
            }

            ITfRange* rightRange = nullptr;
            if (SUCCEEDED(sel.range->Clone(&rightRange)) && rightRange) {
                rightRange->Collapse(ec, TF_ANCHOR_END);
                LONG shifted = 0;
                if (SUCCEEDED(rightRange->ShiftEnd(ec, 24, &shifted, nullptr)) && shifted > 0) {
                    wchar_t buf[32] = {};
                    ULONG got = 0;
                    if (SUCCEEDED(rightRange->GetText(ec, 0, buf, 24, &got)) && got > 0) {
                        rightCtx.assign(buf, got);
                    }
                }
                rightRange->Release();
            }

            m_svc->Pipe().SendUpdateContext(m_svc->SessionId(), leftCtx, rightCtx);
            sel.range->Release();
        }
        return S_OK;
    }
};

struct PasswordQueryResult {
    std::atomic<bool> queried{ false };
    std::atomic<bool> isPassword{ false };
};

bool CheckVariantHasPasswordScope(const VARIANT& var) {
    if (var.vt != VT_UNKNOWN || !var.punkVal) return false;
    bool isPwd = false;
    ITfInputScope* inputScope = nullptr;
    if (SUCCEEDED(var.punkVal->QueryInterface(IID_ITfInputScope, reinterpret_cast<void**>(&inputScope))) && inputScope) {
        InputScope* scopes = nullptr;
        UINT count = 0;
        if (SUCCEEDED(inputScope->GetInputScopes(&scopes, &count)) && scopes) {
            for (UINT i = 0; i < count; ++i) {
                if (scopes[i] == IS_PASSWORD || scopes[i] == IS_NUMERIC_PASSWORD) {
                    isPwd = true;
                    break;
                }
            }
            CoTaskMemFree(scopes);
        }
        inputScope->Release();
    }
    return isPwd;
}

bool CheckReadOnlyPropHasPasswordScope(ITfReadOnlyProperty* prop, TfEditCookie ec, ITfRange* range) {
    if (!prop || !range) return false;
    VARIANT var;
    VariantInit(&var);
    HRESULT hrVal = prop->GetValue(ec, range, &var);
    if (SUCCEEDED(hrVal) && var.vt == VT_UNKNOWN && var.punkVal) {
        const bool isPwd = CheckVariantHasPasswordScope(var);
        VariantClear(&var);
        return isPwd;
    }
    VariantClear(&var);

    // Fallback: enumerate property ranges covering `range` (works on both ITfReadOnlyProperty and ITfProperty).
    bool isPwd = false;
    IEnumTfRanges* enumRanges = nullptr;
    if (SUCCEEDED(prop->EnumRanges(ec, &enumRanges, range)) && enumRanges) {
        ITfRange* scopeRange = nullptr;
        ULONG got = 0;
        if (SUCCEEDED(enumRanges->Next(1, &scopeRange, &got)) && got > 0 && scopeRange) {
            VariantInit(&var);
            if (SUCCEEDED(prop->GetValue(ec, scopeRange, &var))) {
                isPwd = CheckVariantHasPasswordScope(var);
            }
            VariantClear(&var);
            scopeRange->Release();
        }
        enumRanges->Release();
    }
    return isPwd;
}

// Read-only synchronous edit session querying GUID_PROP_INPUTSCOPE for IS_PASSWORD / IS_NUMERIC_PASSWORD
// (used by Chromium, Edge, Firefox, Electron, WebView2, WinUI 3 / UWP, and WPF password inputs).
class InputScopeQueryEditSession : public BaseEditSession {
public:
    InputScopeQueryEditSession(ZimeTextService* svc, ITfContext* ctx, std::shared_ptr<PasswordQueryResult> result)
        : BaseEditSession(svc, ctx), m_result(std::move(result)) {}

    STDMETHODIMP DoEditSession(TfEditCookie ec) override {
        bool isPwd = false;
        ITfRange* selRange = nullptr;
        TF_SELECTION sel{};
        ULONG fetched = 0;
        if (SUCCEEDED(m_ctx->GetSelection(ec, TF_DEFAULT_SELECTION, 1, &sel, &fetched)) && fetched > 0 && sel.range) {
            selRange = sel.range;
        }
        ITfRange* startRange = nullptr;
        if (!selRange) {
            m_ctx->GetStart(ec, &startRange);
        }
        ITfRange* targetRange = selRange ? selRange : startRange;

        if (targetRange) {
            // 1. Primary path: ITfContext::GetAppProperty returns application-supplied properties
            //    exposed via ITextStoreACP::RetrieveRequestedAttrs (Chromium/Edge/Firefox/Electron/WPF/WinUI).
            ITfReadOnlyProperty* appProp = nullptr;
            if (SUCCEEDED(m_ctx->GetAppProperty(kGuidPropInputScope, &appProp)) && appProp) {
                isPwd = CheckReadOnlyPropHasPasswordScope(appProp, ec, targetRange);
                if (!isPwd && selRange) {
                    ITfRange* docStart = nullptr;
                    if (SUCCEEDED(m_ctx->GetStart(ec, &docStart)) && docStart) {
                        isPwd = CheckReadOnlyPropHasPasswordScope(appProp, ec, docStart);
                        docStart->Release();
                    }
                }
                appProp->Release();
            }
            // 2. Fallback path: TIP-stored property for hosts that attach InputScope via ITfProperty.
            if (!isPwd) {
                ITfProperty* tipProp = nullptr;
                if (SUCCEEDED(m_ctx->GetProperty(kGuidPropInputScope, &tipProp)) && tipProp) {
                    isPwd = CheckReadOnlyPropHasPasswordScope(tipProp, ec, targetRange);
                    tipProp->Release();
                }
            }
        }

        if (selRange) selRange->Release();
        if (startRange) startRange->Release();
        if (m_result) {
            m_result->isPassword.store(isPwd, std::memory_order_relaxed);
            m_result->queried.store(true, std::memory_order_release);
        }
        return S_OK;
    }

private:
    std::shared_ptr<PasswordQueryResult> m_result;
};

} // namespace

ZimeTextService::ZimeTextService() {
    DllAddRef();
    m_sessionId = (static_cast<uint64_t>(GetCurrentProcessId()) << 32) | g_nextSessionId.fetch_add(1);
}

ZimeTextService::~ZimeTextService() {
    SetComposition(nullptr);
    if (m_activeContext) {
        m_activeContext->Release();
        m_activeContext = nullptr;
    }
    DllRelease();
}

void ZimeTextService::SetComposition(ITfComposition* comp) {
    if (m_composition) {
        m_composition->Release();
        m_composition = nullptr;
    }
    if (comp) {
        m_composition = comp;
        m_composition->AddRef();
    }
}

STDMETHODIMP ZimeTextService::QueryInterface(REFIID riid, void** ppvObj) {
    if (!ppvObj) return E_INVALIDARG;
    *ppvObj = nullptr;
    if (IsEqualIID(riid, IID_IUnknown) ||
        IsEqualIID(riid, IID_ITfTextInputProcessor) ||
        IsEqualIID(riid, IID_ITfTextInputProcessorEx)) {
        *ppvObj = static_cast<ITfTextInputProcessorEx*>(this);
    } else if (IsEqualIID(riid, IID_ITfThreadMgrEventSink)) {
        *ppvObj = static_cast<ITfThreadMgrEventSink*>(this);
    } else if (IsEqualIID(riid, IID_ITfKeyEventSink)) {
        *ppvObj = static_cast<ITfKeyEventSink*>(this);
    } else if (IsEqualIID(riid, IID_ITfCompositionSink)) {
        *ppvObj = static_cast<ITfCompositionSink*>(this);
    } else if (IsEqualIID(riid, IID_ITfDisplayAttributeProvider)) {
        *ppvObj = static_cast<ITfDisplayAttributeProvider*>(this);
    } else if (IsEqualIID(riid, IID_ITfCompartmentEventSink)) {
        *ppvObj = static_cast<ITfCompartmentEventSink*>(this);
    } else {
        return E_NOINTERFACE;
    }
    AddRef();
    return S_OK;
}

STDMETHODIMP_(ULONG) ZimeTextService::AddRef() {
    return static_cast<ULONG>(m_ref.fetch_add(1) + 1);
}

STDMETHODIMP_(ULONG) ZimeTextService::Release() {
    LONG r = m_ref.fetch_sub(1) - 1;
    if (r == 0) delete this;
    return static_cast<ULONG>(r);
}

STDMETHODIMP ZimeTextService::Activate(ITfThreadMgr* ptim, TfClientId tid) {
    return ActivateEx(ptim, tid, 0);
}

STDMETHODIMP ZimeTextService::ActivateEx(ITfThreadMgr* ptim, TfClientId tid, DWORD /*dwFlags*/) {
    if (!ptim) return E_INVALIDARG;
    m_threadMgr = ptim;
    m_threadMgr->AddRef();
    m_clientId = tid;

    CreateSyncWindow();
    InitDisplayAttrAtom();
    if (!InitThreadMgrSink() || !InitKeyEventSink()) {
        Deactivate();
        return E_FAIL;
    }
    // Ensure GUID_COMPARTMENT_KEYBOARD_OPENCLOSE starts open for normal editable apps (Windows 10/11
    // may leave it 0 on fresh thread activation), BEFORE advising the compartment sink so we
    // only react to subsequent external ImmSetOpenStatus(FALSE) calls from games/remote apps.
    ITfDocumentMgr* docMgr = nullptr;
    const bool hasDoc = SUCCEEDED(m_threadMgr->GetFocus(&docMgr)) && docMgr != nullptr;
    const bool focusDisabled = hasDoc && IsDocumentDisabled(docMgr);
    if (!focusDisabled && !IsKeyboardOpen()) {
        SetKeyboardOpen(true);
    }
    InitCompartmentSink();
    InitLangBarItem();

    // Only activate IME session when a valid, editable, non-disabled, non-password focus document exists.
    if (hasDoc) {
        SyncDocCompartmentSinks(docMgr);
        if (!focusDisabled && IsKeyboardOpen()) {
            OnSetFocus(docMgr, nullptr);
        } else {
            HandleContextDisabled(focusDisabled);
        }
        docMgr->Release();
    }
    return S_OK;
}

STDMETHODIMP ZimeTextService::Deactivate() {
    HideOverlayWindow();
    ServerReply focusOutRep;
    if (m_hasServerFocus) {
        m_hasServerFocus = false;
        focusOutRep = m_pipe.SendFocusOut(m_sessionId);
    }
    if (m_composition && m_activeContext) {
        FinalizeInterruptedComposition(m_activeContext, focusOutRep);
    }
    m_pipe.Disconnect();

    SetComposition(nullptr);
    if (m_activeContext) {
        m_activeContext->Release();
        m_activeContext = nullptr;
    }

    UninitLangBarItem();
    UninitDocCompartmentSinks();
    UninitCompartmentSink();
    UninitKeyEventSink();
    UninitThreadMgrSink();
    DestroySyncWindow();

    m_lastQueriedContext = nullptr;
    m_lastContextIsPassword = false;

    if (m_threadMgr) {
        m_threadMgr->Release();
        m_threadMgr = nullptr;
    }
    m_clientId = TF_CLIENTID_NULL;
    return S_OK;
}

bool ZimeTextService::InitThreadMgrSink() {
    ITfSource* src = nullptr;
    if (FAILED(m_threadMgr->QueryInterface(IID_ITfSource, reinterpret_cast<void**>(&src))) || !src) {
        return false;
    }
    HRESULT hr = src->AdviseSink(IID_ITfThreadMgrEventSink, static_cast<ITfThreadMgrEventSink*>(this), &m_threadMgrSinkCookie);
    src->Release();
    return SUCCEEDED(hr);
}

void ZimeTextService::UninitThreadMgrSink() {
    if (m_threadMgr && m_threadMgrSinkCookie != TF_INVALID_COOKIE) {
        ITfSource* src = nullptr;
        if (SUCCEEDED(m_threadMgr->QueryInterface(IID_ITfSource, reinterpret_cast<void**>(&src))) && src) {
            src->UnadviseSink(m_threadMgrSinkCookie);
            src->Release();
        }
        m_threadMgrSinkCookie = TF_INVALID_COOKIE;
    }
}

bool ZimeTextService::InitKeyEventSink() {
    ITfKeystrokeMgr* km = nullptr;
    if (FAILED(m_threadMgr->QueryInterface(IID_ITfKeystrokeMgr, reinterpret_cast<void**>(&km))) || !km) {
        return false;
    }
    HRESULT hr = km->AdviseKeyEventSink(m_clientId, static_cast<ITfKeyEventSink*>(this), TRUE);
    km->Release();
    return SUCCEEDED(hr);
}

void ZimeTextService::UninitKeyEventSink() {
    if (!m_threadMgr) return;
    ITfKeystrokeMgr* km = nullptr;
    if (SUCCEEDED(m_threadMgr->QueryInterface(IID_ITfKeystrokeMgr, reinterpret_cast<void**>(&km))) && km) {
        km->UnadviseKeyEventSink(m_clientId);
        km->Release();
    }
}

bool ZimeTextService::InitCompartmentSink() {
    if (!m_threadMgr) return false;
    ITfCompartmentMgr* compMgr = nullptr;
    if (FAILED(m_threadMgr->QueryInterface(IID_ITfCompartmentMgr, reinterpret_cast<void**>(&compMgr))) || !compMgr) {
        return false;
    }
    auto* sink = static_cast<ITfCompartmentEventSink*>(this);
    AdviseCompartmentSink(compMgr, GUID_COMPARTMENT_KEYBOARD_DISABLED, sink, &m_compDisabledCookie);
    AdviseCompartmentSink(compMgr, GUID_COMPARTMENT_EMPTYCONTEXT, sink, &m_compEmptyCookie);
    AdviseCompartmentSink(compMgr, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, sink, &m_compOpenCloseCookie);
    compMgr->Release();
    return true;
}

void ZimeTextService::UninitCompartmentSink() {
    if (!m_threadMgr) return;
    ITfCompartmentMgr* compMgr = nullptr;
    if (SUCCEEDED(m_threadMgr->QueryInterface(IID_ITfCompartmentMgr, reinterpret_cast<void**>(&compMgr))) && compMgr) {
        UnadviseCompartmentSink(compMgr, GUID_COMPARTMENT_KEYBOARD_DISABLED, &m_compDisabledCookie);
        UnadviseCompartmentSink(compMgr, GUID_COMPARTMENT_EMPTYCONTEXT, &m_compEmptyCookie);
        UnadviseCompartmentSink(compMgr, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, &m_compOpenCloseCookie);
        compMgr->Release();
    }
}

void ZimeTextService::UninitDocCompartmentSinks() {
    if (m_sinkContext) {
        ITfCompartmentMgr* compMgr = nullptr;
        if (SUCCEEDED(m_sinkContext->QueryInterface(IID_ITfCompartmentMgr, reinterpret_cast<void**>(&compMgr))) && compMgr) {
            UnadviseCompartmentSink(compMgr, GUID_COMPARTMENT_KEYBOARD_DISABLED, &m_ctxCompDisabledCookie);
            UnadviseCompartmentSink(compMgr, GUID_COMPARTMENT_EMPTYCONTEXT, &m_ctxCompEmptyCookie);
            compMgr->Release();
        }
        m_sinkContext->Release();
        m_sinkContext = nullptr;
    }
    if (m_sinkDocMgr) {
        ITfCompartmentMgr* compMgr = nullptr;
        if (SUCCEEDED(m_sinkDocMgr->QueryInterface(IID_ITfCompartmentMgr, reinterpret_cast<void**>(&compMgr))) && compMgr) {
            UnadviseCompartmentSink(compMgr, GUID_COMPARTMENT_KEYBOARD_DISABLED, &m_docCompDisabledCookie);
            UnadviseCompartmentSink(compMgr, GUID_COMPARTMENT_EMPTYCONTEXT, &m_docCompEmptyCookie);
            compMgr->Release();
        }
        m_sinkDocMgr->Release();
        m_sinkDocMgr = nullptr;
    }
    m_lastQueriedContext = nullptr;
    m_lastContextIsPassword = false;
}

void ZimeTextService::SyncDocCompartmentSinks(ITfDocumentMgr* docMgr) {
    ITfContext* topCtx = nullptr;
    if (docMgr) {
        docMgr->GetTop(&topCtx);
    }
    if (docMgr == m_sinkDocMgr && topCtx == m_sinkContext) {
        if (topCtx) topCtx->Release();
        return;
    }
    UninitDocCompartmentSinks();
    auto* sink = static_cast<ITfCompartmentEventSink*>(this);
    if (docMgr) {
        m_sinkDocMgr = docMgr;
        m_sinkDocMgr->AddRef();
        ITfCompartmentMgr* compMgr = nullptr;
        if (SUCCEEDED(m_sinkDocMgr->QueryInterface(IID_ITfCompartmentMgr, reinterpret_cast<void**>(&compMgr))) && compMgr) {
            AdviseCompartmentSink(compMgr, GUID_COMPARTMENT_KEYBOARD_DISABLED, sink, &m_docCompDisabledCookie);
            AdviseCompartmentSink(compMgr, GUID_COMPARTMENT_EMPTYCONTEXT, sink, &m_docCompEmptyCookie);
            compMgr->Release();
        }
    }
    if (topCtx) {
        m_sinkContext = topCtx; // transfer AddRef
        ITfCompartmentMgr* compMgr = nullptr;
        if (SUCCEEDED(m_sinkContext->QueryInterface(IID_ITfCompartmentMgr, reinterpret_cast<void**>(&compMgr))) && compMgr) {
            AdviseCompartmentSink(compMgr, GUID_COMPARTMENT_KEYBOARD_DISABLED, sink, &m_ctxCompDisabledCookie);
            AdviseCompartmentSink(compMgr, GUID_COMPARTMENT_EMPTYCONTEXT, sink, &m_ctxCompEmptyCookie);
            compMgr->Release();
        }
    }
}

bool ZimeTextService::IsPasswordContext(ITfContext* pic) const {
    if (IsFocusedHwndPassword()) {
        return true;
    }
    if (!pic || m_clientId == TF_CLIENTID_NULL) {
        return false;
    }
    auto result = std::make_shared<PasswordQueryResult>();
    auto* self = const_cast<ZimeTextService*>(this);
    auto* sess = new (std::nothrow) InputScopeQueryEditSession(self, pic, result);
    if (!sess) {
        return false;
    }
    HRESULT hrSess = S_OK;
    HRESULT hr = pic->RequestEditSession(m_clientId, sess, TF_ES_SYNC | TF_ES_READ, &hrSess);
    sess->Release();
    if (SUCCEEDED(hr) && SUCCEEDED(hrSess) && result->queried.load(std::memory_order_acquire)) {
        const bool isPwd = result->isPassword.load(std::memory_order_relaxed);
        m_lastQueriedContext = pic;
        m_lastContextIsPassword = isPwd;
        return isPwd;
    }
    if (pic == m_lastQueriedContext) {
        return m_lastContextIsPassword;
    }
    return false;
}

bool ZimeTextService::IsDocumentDisabled(ITfDocumentMgr* docMgr) const {
    if (!m_threadMgr || !docMgr) {
        return true;
    }
    if (IsContextCompartmentDisabled(m_threadMgr) || IsContextCompartmentDisabled(docMgr)) {
        return true;
    }
    ITfContext* topCtx = nullptr;
    if (FAILED(docMgr->GetTop(&topCtx)) || !topCtx) {
        return true;
    }
    TF_STATUS status{};
    bool disabled = IsContextCompartmentDisabled(topCtx)
        || (SUCCEEDED(topCtx->GetStatus(&status)) && ((status.dwDynamicFlags & TF_SD_READONLY) != 0))
        || IsPasswordContext(topCtx);
    topCtx->Release();
    return disabled;
}

bool ZimeTextService::IsKeyboardDisabled(ITfContext* pic) const {
    if (!m_threadMgr) {
        return true;
    }
    if (IsContextCompartmentDisabled(m_threadMgr)) {
        return true;
    }
    if (!pic) {
        ITfDocumentMgr* docMgr = nullptr;
        if (FAILED(m_threadMgr->GetFocus(&docMgr)) || !docMgr) {
            return true;
        }
        bool disabled = IsDocumentDisabled(docMgr);
        docMgr->Release();
        return disabled;
    }
    if (IsContextCompartmentDisabled(pic)) {
        return true;
    }
    TF_STATUS status{};
    if (SUCCEEDED(pic->GetStatus(&status)) && ((status.dwDynamicFlags & TF_SD_READONLY) != 0)) {
        return true;
    }
    if (IsPasswordContext(pic)) {
        return true;
    }
    ITfDocumentMgr* docMgr = nullptr;
    if (FAILED(pic->GetDocumentMgr(&docMgr)) || !docMgr) {
        if (FAILED(m_threadMgr->GetFocus(&docMgr)) || !docMgr) {
            return true;
        }
    }
    bool disabled = IsContextCompartmentDisabled(docMgr);
    docMgr->Release();
    return disabled;
}

bool ZimeTextService::IsKeyboardOpen() const {
    if (!m_threadMgr) return false;
    DWORD val = 1;
    if (GetCompartmentDWORD(m_threadMgr, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, &val)) {
        return val != 0;
    }
    return true;
}

void ZimeTextService::SetKeyboardOpen(bool open) {
    if (!m_threadMgr) return;
    SetCompartmentDWORD(m_threadMgr, m_clientId, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE, open ? 1 : 0);
}

bool ZimeTextService::IsForegroundInputThread() const {
    HWND fg = GetForegroundWindow();
    if (!fg) return false;

    const DWORD curPid = GetCurrentProcessId();
    DWORD fgPid = 0;
    const DWORD fgTid = GetWindowThreadProcessId(fg, &fgPid);
    if (fgPid == curPid) return true;

    // Handle UWP (ApplicationFrameHost) and out-of-proc embedded child windows (e.g. WebView2/OLE)
    // where GetForegroundWindow() belongs to the host process while keyboard focus belongs to us.
    GUITHREADINFO gui = {};
    gui.cbSize = sizeof(gui);
    if (fgTid != 0 && GetGUIThreadInfo(fgTid, &gui)) {
        if (gui.hwndFocus) {
            DWORD focusPid = 0;
            GetWindowThreadProcessId(gui.hwndFocus, &focusPid);
            if (focusPid == curPid) return true;
        }
        if (gui.hwndActive) {
            DWORD activePid = 0;
            GetWindowThreadProcessId(gui.hwndActive, &activePid);
            if (activePid == curPid) return true;
        }
    }

    HWND localFocus = GetFocus();
    if (localFocus && IsWindowVisible(localFocus)) {
        HWND root = GetAncestor(localFocus, GA_ROOT);
        if (root == fg) return true;
    }

    return false;
}

bool ZimeTextService::NotifyFocusIn() {
    if (!IsForegroundInputThread()) {
        return false;
    }
    SyncDisabledState(false);
    ServerReply rep = m_pipe.SendFocusIn(m_sessionId, m_syncHwnd);
    if (rep.ok) {
        m_hasServerFocus = true;
        m_wantsCtrlAltCombos = rep.wantsCtrlAltCombos;
        SyncPassthroughState(rep.passthrough);
    }
    return rep.ok;
}

void ZimeTextService::EnsureServerFocus() {
    if (m_hasServerFocus) return;
    NotifyFocusIn();
}

void ZimeTextService::FinalizeInterruptedComposition(ITfContext* ctx, const ServerReply& rep) {
    if (!m_composition || !ctx) return;
    ITfEditSession* sess = nullptr;
    if (rep.ok && rep.commit.has_value() && !rep.commit->empty()) {
        sess = new (std::nothrow) CommitEditSession(this, ctx, *rep.commit);
    } else {
        sess = new (std::nothrow) CancelEditSession(this, ctx);
    }
    if (!sess) return;
    HRESULT hrSess = S_OK;
    // Prefer synchronous execution so the preedit is cleared/committed BEFORE focus leaves or
    // the host tears down the document; fall back to async only if the store forbids sync locks.
    HRESULT hr = ctx->RequestEditSession(m_clientId, sess, TF_ES_SYNC | TF_ES_READWRITE, &hrSess);
    if (hr == TF_E_SYNCHRONOUS) {
        ctx->RequestEditSession(m_clientId, sess, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE, &hrSess);
    }
    sess->Release();
}

void ZimeTextService::HandleContextDisabled(bool markLangBarDisabled) {
    m_modAloneVk = 0;
    m_comboEatenInTest = false;
    CancelBootBuffer();
    HideOverlayWindow();
    ServerReply focusOutRep;
    if (m_hasServerFocus) {
        m_hasServerFocus = false;
        focusOutRep = m_pipe.SendFocusOut(m_sessionId);
    }
    if (m_composition && m_activeContext) {
        FinalizeInterruptedComposition(m_activeContext, focusOutRep);
    }
    if (m_activeContext) {
        m_activeContext->Release();
        m_activeContext = nullptr;
    }
    SyncDisabledState(markLangBarDisabled);
}

bool ZimeTextService::InitLangBarItem() {
    ITfLangBarItemMgr* mgr = nullptr;
    if (FAILED(m_threadMgr->QueryInterface(IID_ITfLangBarItemMgr, reinterpret_cast<void**>(&mgr))) || !mgr) {
        return false;
    }
    m_langBarItem = new (std::nothrow) ZimeLangBarItem(this);
    if (!m_langBarItem) {
        mgr->Release();
        return false;
    }
    HRESULT hr = mgr->AddItem(m_langBarItem);
    mgr->Release();
    if (FAILED(hr)) {
        m_langBarItem->DetachService();
        m_langBarItem->Release();
        m_langBarItem = nullptr;
        return false;
    }
    return true;
}

void ZimeTextService::UninitLangBarItem() {
    if (!m_langBarItem) return;
    if (m_threadMgr) {
        ITfLangBarItemMgr* mgr = nullptr;
        if (SUCCEEDED(m_threadMgr->QueryInterface(IID_ITfLangBarItemMgr, reinterpret_cast<void**>(&mgr))) && mgr) {
            mgr->RemoveItem(m_langBarItem);
            mgr->Release();
        }
    }
    m_langBarItem->DetachService();
    m_langBarItem->Release();
    m_langBarItem = nullptr;
}

bool ZimeTextService::InitDisplayAttrAtom() {
    ITfCategoryMgr* catMgr = nullptr;
    if (SUCCEEDED(CoCreateInstance(CLSID_TF_CategoryMgr, nullptr, CLSCTX_INPROC_SERVER,
                                   IID_ITfCategoryMgr, reinterpret_cast<void**>(&catMgr))) && catMgr) {
        catMgr->RegisterGUID(GUID_ZimeDisplayAttrInput, &m_displayAttrAtom);
        catMgr->Release();
        return true;
    }
    return false;
}

void ZimeTextService::CreateSyncWindow() {
    WNDCLASSEXW wc{};
    wc.cbSize = sizeof(wc);
    wc.lpfnWndProc = SyncWndProc;
    wc.hInstance = g_hInst;
    wc.lpszClassName = kSyncWndClass;
    RegisterClassExW(&wc);

    m_syncHwnd = CreateWindowExW(
        0,
        kSyncWndClass,
        L"ZIME TSF Sync",
        0,
        0, 0, 0, 0,
        HWND_MESSAGE,
        nullptr,
        g_hInst,
        this);

    if (m_syncHwnd) {
        // Allow zime-server.exe (medium integrity) to notify even AppContainer/UWP TSF hosts
        ChangeWindowMessageFilterEx(m_syncHwnd, WM_ZIME_SYNC, MSGFLT_ALLOW, nullptr);
        ChangeWindowMessageFilterEx(m_syncHwnd, WM_COPYDATA, MSGFLT_ALLOW, nullptr);
    }
}

void ZimeTextService::DestroySyncWindow() {
    CancelBootBuffer();
    DestroyOverlayWindow();
    if (m_syncHwnd) {
        DestroyWindow(m_syncHwnd);
        m_syncHwnd = nullptr;
    }
}

namespace {
constexpr ULONG_PTR kZimeOverlayMagic = 0x5A494D45; // "ZIME"
constexpr wchar_t kOverlayWndClass[] = L"ZimeTsfOverlayClass";

struct ZimeOverlayHeader {
    uint32_t visible;
    int32_t win_x;
    int32_t win_y;
    uint32_t px_w;
    uint32_t px_h;
};

DWORD QueryWindowBandTsf(HWND hwnd) {
    if (!hwnd) return 1;
    using GetWindowBandFn = BOOL(WINAPI*)(HWND, DWORD*);
    static GetWindowBandFn fn = reinterpret_cast<GetWindowBandFn>(
        GetProcAddress(GetModuleHandleW(L"user32.dll"), "GetWindowBand"));
    if (!fn) return 1;
    DWORD band = 1;
    return fn(hwnd, &band) ? band : 1;
}

HWND CreateWindowInBandTsf(
    DWORD exStyle,
    LPCWSTR className,
    LPCWSTR windowName,
    DWORD style,
    int x, int y, int w, int h,
    HWND parent,
    HMENU menu,
    HINSTANCE hInst,
    LPVOID param,
    DWORD band)
{
    using CreateWindowInBandFn = HWND(WINAPI*)(
        DWORD, LPCWSTR, LPCWSTR, DWORD, int, int, int, int, HWND, HMENU, HINSTANCE, LPVOID, DWORD);
    static CreateWindowInBandFn fn = reinterpret_cast<CreateWindowInBandFn>(
        GetProcAddress(GetModuleHandleW(L"user32.dll"), "CreateWindowInBand"));
    if (fn && band > 1) {
        HWND hwnd = fn(exStyle, className, windowName, style, x, y, w, h, parent, menu, hInst, param, band);
        if (hwnd) return hwnd;
        if (parent) {
            hwnd = fn(exStyle, className, windowName, style, x, y, w, h, nullptr, menu, hInst, param, band);
            if (hwnd) return hwnd;
        }
    }
    return CreateWindowExW(exStyle, className, windowName, style, x, y, w, h, parent, menu, hInst, param);
}
} // namespace

LRESULT CALLBACK ZimeTextService::OverlayWndProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
    if (msg == WM_MOUSEACTIVATE) {
        return MA_NOACTIVATE;
    }
    if (msg == WM_NCHITTEST) {
        return HTTRANSPARENT;
    }
    return DefWindowProcW(hwnd, msg, wp, lp);
}

void ZimeTextService::HideOverlayWindow() {
    if (m_overlayHwnd && IsWindow(m_overlayHwnd)) {
        ShowWindow(m_overlayHwnd, SW_HIDE);
    }
}

void ZimeTextService::DestroyOverlayWindow() {
    if (m_overlayHwnd) {
        if (IsWindow(m_overlayHwnd)) {
            DestroyWindow(m_overlayHwnd);
        }
        m_overlayHwnd = nullptr;
    }
    m_overlayBand = 0;
    m_overlayOwner = nullptr;
}

BOOL ZimeTextService::OnOverlayCopyData(const COPYDATASTRUCT* cds) {
    if (!cds || cds->dwData != kZimeOverlayMagic || cds->cbData < sizeof(ZimeOverlayHeader) || !cds->lpData) {
        return FALSE;
    }
    ZimeOverlayHeader hdr{};
    memcpy(&hdr, cds->lpData, sizeof(ZimeOverlayHeader));
    if (!hdr.visible) {
        HideOverlayWindow();
        return TRUE;
    }
    if (hdr.px_w == 0 || hdr.px_h == 0 || hdr.px_w > 4096 || hdr.px_h > 4096) {
        return FALSE;
    }
    const size_t pixelBytes = static_cast<size_t>(hdr.px_w) * static_cast<size_t>(hdr.px_h) * 4;
    if (cds->cbData < sizeof(ZimeOverlayHeader) + pixelBytes) {
        return FALSE;
    }

    HWND fg = GetForegroundWindow();
    DWORD fgBand = QueryWindowBandTsf(fg);
    DWORD fgPid = 0;
    if (fg) {
        GetWindowThreadProcessId(fg, &fgPid);
    }
    HWND owner = (fg && fgPid == GetCurrentProcessId()) ? fg : nullptr;

    if (!m_overlayHwnd || !IsWindow(m_overlayHwnd) || m_overlayBand != fgBand || m_overlayOwner != owner) {
        DestroyOverlayWindow();
        WNDCLASSEXW wc{};
        wc.cbSize = sizeof(wc);
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = OverlayWndProc;
        wc.hInstance = g_hInst;
        wc.lpszClassName = kOverlayWndClass;
        RegisterClassExW(&wc);

        m_overlayHwnd = CreateWindowInBandTsf(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            kOverlayWndClass,
            L"ZIME Candidate Overlay",
            WS_POPUP,
            0, 0, 1, 1,
            owner,
            nullptr,
            g_hInst,
            nullptr,
            fgBand);
        if (!m_overlayHwnd) {
            return FALSE;
        }
        m_overlayBand = fgBand;
        m_overlayOwner = owner;
    }

    HDC hdcMem = CreateCompatibleDC(nullptr);
    if (!hdcMem) return FALSE;

    BITMAPINFO bmi{};
    bmi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    bmi.bmiHeader.biWidth = static_cast<LONG>(hdr.px_w);
    bmi.bmiHeader.biHeight = -static_cast<LONG>(hdr.px_h);
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    void* bits = nullptr;
    HBITMAP hbm = CreateDIBSection(hdcMem, &bmi, DIB_RGB_COLORS, &bits, nullptr, 0);
    if (!hbm || !bits) {
        if (hbm) DeleteObject(hbm);
        DeleteDC(hdcMem);
        return FALSE;
    }
    const uint8_t* srcPixels = reinterpret_cast<const uint8_t*>(cds->lpData) + sizeof(ZimeOverlayHeader);
    memcpy(bits, srcPixels, pixelBytes);

    HGDIOBJ oldObj = SelectObject(hdcMem, hbm);
    POINT dstPt{ hdr.win_x, hdr.win_y };
    POINT srcPt{ 0, 0 };
    SIZE sz{ static_cast<LONG>(hdr.px_w), static_cast<LONG>(hdr.px_h) };
    BLENDFUNCTION blend{};
    blend.BlendOp = AC_SRC_OVER;
    blend.SourceConstantAlpha = 255;
    blend.AlphaFormat = AC_SRC_ALPHA;

    UpdateLayeredWindow(m_overlayHwnd, nullptr, &dstPt, &sz, hdcMem, &srcPt, 0, &blend, ULW_ALPHA);
    SetWindowPos(m_overlayHwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE);
    ShowWindow(m_overlayHwnd, SW_SHOWNOACTIVATE);

    SelectObject(hdcMem, oldObj);
    DeleteObject(hbm);
    DeleteDC(hdcMem);
    return TRUE;
}

LRESULT CALLBACK ZimeTextService::SyncWndProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
    if (msg == WM_NCCREATE) {
        auto* cs = reinterpret_cast<CREATESTRUCTW*>(lp);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(cs->lpCreateParams));
        return TRUE;
    }
    if (msg == WM_COPYDATA) {
        auto* self = reinterpret_cast<ZimeTextService*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
        if (self) {
            return self->OnOverlayCopyData(reinterpret_cast<const COPYDATASTRUCT*>(lp));
        }
        return FALSE;
    }
    if (msg == WM_ZIME_SYNC) {
        auto* self = reinterpret_cast<ZimeTextService*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
        if (self) {
            self->OnSyncMessage();
        }
        return 0;
    }
    if (msg == WM_TIMER && wp == kBootRetryTimerId) {
        auto* self = reinterpret_cast<ZimeTextService*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
        if (self) {
            self->OnBootRetryTimer();
        }
        return 0;
    }
    return DefWindowProcW(hwnd, msg, wp, lp);
}

void ZimeTextService::OnSyncMessage() {
    ITfContext* ctx = m_activeContext;
    if (ctx) {
        ctx->AddRef();
    } else if (m_threadMgr) {
        ITfDocumentMgr* doc = nullptr;
        if (SUCCEEDED(m_threadMgr->GetFocus(&doc)) && doc) {
            doc->GetTop(&ctx);
            doc->Release();
        }
    }

    if (ctx && !IsKeyboardDisabled(ctx) && IsKeyboardOpen()) {
        for (int i = 0; i < 16; ++i) {
            ServerReply reply = m_pipe.SendPollPending(m_sessionId);
            if (reply.ok) {
                SyncPassthroughState(reply.passthrough);
            }
            if (!reply.ok || !reply.eaten) {
                break;
            }
            ApplyServerReply(ctx, reply);
        }
    }

    if (ctx) {
        ctx->Release();
    }
}

bool ZimeTextService::ShouldBufferBootKey(UINT vk, const std::wstring& ch, bool shift) const {
    bool hasBuf = !m_bootKeys.empty();
    if (hasBuf) {
        if (vk == VK_BACK || vk == VK_ESCAPE || vk == VK_SPACE || vk == VK_RETURN) {
            return true;
        }
        if (vk >= '1' && vk <= '9' && !shift) {
            return true;
        }
    }
    if (ch.size() == 1) {
        wchar_t c = ch[0];
        if ((c >= L'a' && c <= L'z') || (hasBuf && c >= L'A' && c <= L'Z')) {
            return hasBuf || !shift;
        }
        if (c == L';' || (hasBuf && c >= 0x20 && c < 0x7F)) {
            return true;
        }
    }
    return false;
}

void ZimeTextService::CancelBootBuffer() {
    if (m_syncHwnd && m_bootBuffering) {
        KillTimer(m_syncHwnd, kBootRetryTimerId);
    }
    m_bootBuffering = false;
    m_bootStartTick = 0;
    m_bootKeys.clear();
    m_bootPreedit.clear();
}

void ZimeTextService::FlushBootBuffer(bool commitRawFallback) {
    if (m_syncHwnd) {
        KillTimer(m_syncHwnd, kBootRetryTimerId);
    }
    auto keys = std::move(m_bootKeys);
    auto preedit = std::move(m_bootPreedit);
    m_bootBuffering = false;
    m_bootStartTick = 0;
    m_bootKeys.clear();
    m_bootPreedit.clear();

    ITfContext* ctx = m_activeContext;
    if (ctx) {
        ctx->AddRef();
    } else if (m_threadMgr) {
        ITfDocumentMgr* doc = nullptr;
        if (SUCCEEDED(m_threadMgr->GetFocus(&doc)) && doc) {
            doc->GetTop(&ctx);
            doc->Release();
        }
    }

    if (commitRawFallback) {
        if (ctx && !preedit.empty()) {
            ServerReply fb;
            fb.ok = true;
            fb.eaten = true;
            fb.commit = preedit;
            fb.composing = false;
            ApplyServerReply(ctx, fb);
        }
        if (ctx) ctx->Release();
        return;
    }

    if (keys.empty()) {
        if (ctx) ctx->Release();
        return;
    }

    ServerReply fi = m_pipe.SendFocusIn(m_sessionId, m_syncHwnd);
    if (fi.ok) {
        m_hasServerFocus = true;
        SyncPassthroughState(fi.passthrough);
    }

    std::wstring combinedCommit;
    bool finalComposing = false;
    std::wstring finalPreedit;
    for (const auto& k : keys) {
        ServerReply rep = m_pipe.SendKey(m_sessionId, k.vk, k.ch, k.shift, k.ctrl, k.alt, true, nullptr);
        if (!rep.ok) {
            // Pipe dropped again; fall back to raw preedit so keystrokes are never lost
            if (ctx && !preedit.empty() && combinedCommit.empty()) {
                ServerReply fb;
                fb.ok = true;
                fb.eaten = true;
                fb.commit = preedit;
                fb.composing = false;
                ApplyServerReply(ctx, fb);
            }
            if (ctx) ctx->Release();
            return;
        }
        SyncPassthroughState(rep.passthrough);
        if (rep.commit.has_value()) {
            combinedCommit += *rep.commit;
        }
        finalComposing = rep.composing;
        finalPreedit = rep.preedit;
    }

    if (ctx) {
        ServerReply merged;
        merged.ok = true;
        merged.eaten = true;
        if (!combinedCommit.empty()) {
            merged.commit = combinedCommit;
        }
        merged.composing = finalComposing;
        merged.preedit = finalPreedit;
        ApplyServerReply(ctx, merged);
        ctx->Release();
    }
}

void ZimeTextService::OnBootRetryTimer() {
    if (!m_bootBuffering) {
        if (m_syncHwnd) KillTimer(m_syncHwnd, kBootRetryTimerId);
        return;
    }
    if (m_pipe.Connect(false)) {
        FlushBootBuffer(false);
        return;
    }
    if (GetTickCount64() - m_bootStartTick > 5000) {
        FlushBootBuffer(true);
    }
}

// ITfThreadMgrEventSink
STDMETHODIMP ZimeTextService::OnInitDocumentMgr(ITfDocumentMgr*) { return S_OK; }
STDMETHODIMP ZimeTextService::OnUninitDocumentMgr(ITfDocumentMgr*) { return S_OK; }
STDMETHODIMP ZimeTextService::OnPushContext(ITfContext*) { return S_OK; }
STDMETHODIMP ZimeTextService::OnPopContext(ITfContext*) { return S_OK; }

STDMETHODIMP ZimeTextService::OnSetFocus(ITfDocumentMgr* pdimFocus, ITfDocumentMgr* /*pdimPrevFocus*/) {
    SyncDocCompartmentSinks(pdimFocus);
    const bool docDisabled = !pdimFocus || IsDocumentDisabled(pdimFocus);
    if (docDisabled || !IsKeyboardOpen()) {
        HandleContextDisabled(docDisabled);
        return S_OK;
    }
    if (m_composition && m_activeContext) {
        ServerReply switchRep;
        if (m_hasServerFocus) {
            switchRep = m_pipe.SendReset(m_sessionId);
        }
        FinalizeInterruptedComposition(m_activeContext, switchRep);
    }
    if (m_activeContext) {
        m_activeContext->Release();
        m_activeContext = nullptr;
    }
    pdimFocus->GetTop(&m_activeContext);
    SyncDisabledState(false);
    // ITfThreadMgrEventSink::OnSetFocus is per-thread and fires even for background/hidden
    // processes (e.g. spawned conhost/powershell/helper processes). Only notify zime-server
    // when this process actually owns the foreground input focus so background activations
    // never hijack the active session or interrupt composition in the foreground app.
    if (!NotifyFocusIn()) {
        return S_OK;
    }
    if (m_activeContext) {
        auto* sess = new (std::nothrow) CaretQueryEditSession(this, m_activeContext);
        if (sess) {
            HRESULT hrSess = S_OK;
            m_activeContext->RequestEditSession(m_clientId, sess, TF_ES_ASYNCDONTCARE | TF_ES_READ, &hrSess);
            sess->Release();
        }
    }
    return S_OK;
}

// ITfKeyEventSink
STDMETHODIMP ZimeTextService::OnSetFocus(BOOL fForeground) {
    if (fForeground) {
        ITfDocumentMgr* docMgr = nullptr;
        const bool hasDoc = m_threadMgr && SUCCEEDED(m_threadMgr->GetFocus(&docMgr)) && docMgr != nullptr;
        SyncDocCompartmentSinks(hasDoc ? docMgr : nullptr);
        const bool docDisabled = !hasDoc || IsDocumentDisabled(docMgr);
        if (docMgr) docMgr->Release();
        if (docDisabled || !IsKeyboardOpen()) {
            HandleContextDisabled(docDisabled);
            return S_OK;
        }
        NotifyFocusIn();
    } else {
        HandleContextDisabled(false);
    }
    return S_OK;
}

std::wstring ZimeTextService::VkToUnicode(UINT vk, LPARAM lParam, bool shift) {
    BYTE ks[256] = {};
    if (shift) ks[VK_SHIFT] = 0x80;
    if ((GetKeyState(VK_CAPITAL) & 1) != 0) ks[VK_CAPITAL] = 0x01;
    if ((GetKeyState(VK_NUMLOCK) & 1) != 0) ks[VK_NUMLOCK] = 0x01;
    wchar_t buf[8] = {};
    UINT scan = (static_cast<UINT>(lParam) >> 16) & 0xFF;
    // Flag 0x04 (Win10 1607+): do not modify internal keyboard dead-key state
    int len = ToUnicode(vk, scan, ks, buf, 8, 4);
    if (len > 0) {
        // Strip ASCII control characters (e.g. \x08 Backspace, \r Enter, \x1b Esc, \t Tab)
        // so non-printable control keys are handled strictly by virtual-key code, never as text.
        if (len == 1 && (buf[0] < 0x20 || buf[0] == 0x7F)) {
            return {};
        }
        return std::wstring(buf, len);
    }
    return {};
}

static int ModifierFamily(UINT vk) {
    if (vk == VK_SHIFT || vk == VK_LSHIFT || vk == VK_RSHIFT) return 1;
    if (vk == VK_CONTROL || vk == VK_LCONTROL || vk == VK_RCONTROL) return 2;
    if (vk == VK_MENU || vk == VK_LMENU || vk == VK_RMENU) return 3;
    return 0;
}

STDMETHODIMP ZimeTextService::OnTestKeyDown(ITfContext* pic, WPARAM wParam, LPARAM lParam, BOOL* pfEaten) {
    if (!pfEaten) return E_INVALIDARG;
    *pfEaten = FALSE;

    const bool ctxDisabled = IsKeyboardDisabled(pic);
    if (ctxDisabled || !IsKeyboardOpen()) {
        HandleContextDisabled(ctxDisabled);
        return S_OK;
    }
    SyncDisabledState(false);

    UINT vk = static_cast<UINT>(wParam);
    bool shift = (GetKeyState(VK_SHIFT) & 0x8000) != 0;
    bool ctrl = (GetKeyState(VK_CONTROL) & 0x8000) != 0;
    bool alt  = (GetKeyState(VK_MENU) & 0x8000) != 0;
    bool win  = ((GetKeyState(VK_LWIN) & 0x8000) != 0) || ((GetKeyState(VK_RWIN) & 0x8000) != 0);
    int modFam = ModifierFamily(vk);
    bool isRepeat = (static_cast<uint64_t>(lParam) & (1ULL << 30)) != 0;

    if (modFam != 0) {
        if (!isRepeat) {
            bool otherMod = win
                || (modFam == 1 && (ctrl || alt))
                || (modFam == 2 && (shift || alt))
                || (modFam == 3 && (shift || ctrl));
            if (!otherMod) {
                m_modAloneVk = vk;
                m_modDownTick = GetTickCount64();
                EnsureServerFocus();
                ServerReply rep = m_pipe.SendTestKey(
                    m_sessionId,
                    vk,
                    L"",
                    modFam == 1,
                    modFam == 2,
                    modFam == 3,
                    true);
                if (rep.ok) {
                    m_wantsCtrlAltCombos = rep.wantsCtrlAltCombos;
                    SyncPassthroughState(rep.passthrough);
                }
            } else {
                m_modAloneVk = 0;
            }
        }
        return S_OK;
    }

    // Any non-modifier keydown immediately cancels lone-modifier tap detection
    m_modAloneVk = 0;
    m_comboEatenInTest = false;
    if (win) return S_OK;
    if ((ctrl || alt) && !m_wantsCtrlAltCombos) return S_OK;

    std::wstring ch = (ctrl || alt) ? std::wstring() : VkToUnicode(vk, lParam, shift);

    if (pic && pic != m_activeContext) {
        if (m_activeContext) m_activeContext->Release();
        m_activeContext = pic;
        m_activeContext->AddRef();
    }

    EnsureServerFocus();
    ServerReply rep = m_pipe.SendTestKey(m_sessionId, vk, ch, shift, ctrl, alt, true, isRepeat);
    if (rep.ok) {
        m_wantsCtrlAltCombos = rep.wantsCtrlAltCombos;
        if (m_bootBuffering) {
            FlushBootBuffer(false);
            rep = m_pipe.SendTestKey(m_sessionId, vk, ch, shift, ctrl, alt, true, isRepeat);
        }
        if (rep.ok) {
            m_wantsCtrlAltCombos = rep.wantsCtrlAltCombos;
            SyncPassthroughState(rep.passthrough);
            if (rep.commit.has_value()) {
                ITfContext* target = pic ? pic : m_activeContext;
                if (target) {
                    ApplyServerReply(target, rep);
                }
            }
            if (rep.eaten) {
                if (ctrl || alt) {
                    m_comboEatenInTest = true;
                }
                *pfEaten = TRUE;
            }
        }
    } else if (!ctrl && !alt && (m_bootBuffering || ZimePipeClient::WasRecentlyLaunched())) {
        if (ShouldBufferBootKey(vk, ch, shift)) {
            *pfEaten = TRUE;
        }
    }
    return S_OK;
}

STDMETHODIMP ZimeTextService::OnTestKeyUp(ITfContext* pic, WPARAM wParam, LPARAM /*lParam*/, BOOL* pfEaten) {
    if (!pfEaten) return E_INVALIDARG;
    *pfEaten = FALSE;

    const bool ctxDisabled = IsKeyboardDisabled(pic);
    if (ctxDisabled || !IsKeyboardOpen()) {
        HandleContextDisabled(ctxDisabled);
        return S_OK;
    }

    UINT vk = static_cast<UINT>(wParam);
    int modFam = ModifierFamily(vk);
    if (modFam != 0) {
        UINT armedVk = m_modAloneVk;
        m_modAloneVk = 0;
        bool shift = (GetKeyState(VK_SHIFT) & 0x8000) != 0;
        bool ctrl = (GetKeyState(VK_CONTROL) & 0x8000) != 0;
        bool alt  = (GetKeyState(VK_MENU) & 0x8000) != 0;
        bool win  = ((GetKeyState(VK_LWIN) & 0x8000) != 0) || ((GetKeyState(VK_RWIN) & 0x8000) != 0);
        bool otherMod = win
            || (modFam == 1 && (ctrl || alt))
            || (modFam == 2 && (shift || alt))
            || (modFam == 3 && (shift || ctrl));
        ULONGLONG elapsed = GetTickCount64() - m_modDownTick;
        if (armedVk != 0 && ModifierFamily(armedVk) == modFam && !otherMod && elapsed < 1500) {
            ServerReply rep = m_pipe.SendTestKey(m_sessionId, armedVk, L"", false, false, false, false);
            if (rep.ok) {
                m_wantsCtrlAltCombos = rep.wantsCtrlAltCombos;
                SyncPassthroughState(rep.passthrough);
                if (rep.commit.has_value()) {
                    ITfContext* target = pic ? pic : m_activeContext;
                    if (target) {
                        ApplyServerReply(target, rep);
                    }
                }
            }
        }
    }
    return S_OK;
}

STDMETHODIMP ZimeTextService::OnKeyDown(ITfContext* pic, WPARAM wParam, LPARAM lParam, BOOL* pfEaten) {
    if (!pfEaten) return E_INVALIDARG;
    *pfEaten = FALSE;
    const bool ctxDisabled = !pic || IsKeyboardDisabled(pic);
    if (ctxDisabled || !IsKeyboardOpen()) {
        HandleContextDisabled(ctxDisabled);
        return S_OK;
    }
    SyncDisabledState(false);

    UINT vk = static_cast<UINT>(wParam);
    bool shift = (GetKeyState(VK_SHIFT) & 0x8000) != 0;
    bool ctrl = (GetKeyState(VK_CONTROL) & 0x8000) != 0;
    bool alt  = (GetKeyState(VK_MENU) & 0x8000) != 0;
    bool win  = ((GetKeyState(VK_LWIN) & 0x8000) != 0) || ((GetKeyState(VK_RWIN) & 0x8000) != 0);
    if (win || ModifierFamily(vk) != 0) {
        return S_OK;
    }
    if (ctrl || alt) {
        if (m_comboEatenInTest) {
            m_comboEatenInTest = false;
            *pfEaten = TRUE;
        }
        return S_OK;
    }
    m_comboEatenInTest = false;

    if (pic != m_activeContext) {
        if (m_activeContext) m_activeContext->Release();
        m_activeContext = pic;
        m_activeContext->AddRef();
    }

    std::wstring ch = VkToUnicode(vk, lParam, shift);

    // Only query caret & surrounding context synchronously when idle and the key can
    // actually start a composition or direct punctuation (never on Backspace/Enter/Space/Nav).
    bool mayStartComp = (!ch.empty() && ch[0] > 0x20 && ch[0] != 0x7F)
        || (vk >= VK_NUMPAD0 && vk <= VK_NUMPAD9);
    if (!m_composition && mayStartComp) {
        auto* qSess = new (std::nothrow) CaretQueryEditSession(this, pic);
        if (qSess) {
            HRESULT hrSess = S_OK;
            pic->RequestEditSession(m_clientId, qSess, TF_ES_SYNC | TF_ES_READ, &hrSess);
            qSess->Release();
        }
    }

    if (m_bootBuffering && m_pipe.Connect(false)) {
        FlushBootBuffer(false);
    }

    bool isRepeat = (static_cast<uint64_t>(lParam) & (1ULL << 30)) != 0;
    EnsureServerFocus();
    ServerReply rep = m_pipe.SendKey(m_sessionId, vk, ch, shift, ctrl, alt, true, nullptr, isRepeat);
    if (rep.ok) {
        SyncPassthroughState(rep.passthrough);
        if (!rep.eaten) {
            return S_OK;
        }
        *pfEaten = TRUE;
        ApplyServerReply(pic, rep);
        return S_OK;
    }

    // Server is still spinning up its Named Pipe after cold-start launch:
    // buffer composable keys locally and replay seamlessly as soon as the pipe opens!
    if ((m_bootBuffering || ZimePipeClient::WasRecentlyLaunched()) && ShouldBufferBootKey(vk, ch, shift)) {
        if (!m_bootBuffering) {
            m_bootBuffering = true;
            m_bootStartTick = GetTickCount64();
            if (m_syncHwnd) {
                SetTimer(m_syncHwnd, kBootRetryTimerId, 50, nullptr);
            }
        }
        if (vk == VK_ESCAPE) {
            CancelBootBuffer();
            ServerReply cancelRep;
            cancelRep.ok = true;
            cancelRep.eaten = true;
            cancelRep.composing = false;
            ApplyServerReply(pic, cancelRep);
        } else if (vk == VK_BACK) {
            if (!m_bootPreedit.empty()) {
                m_bootPreedit.pop_back();
            }
            if (!m_bootKeys.empty()) {
                m_bootKeys.pop_back();
            }
            if (m_bootKeys.empty()) {
                CancelBootBuffer();
            }
            ServerReply preRep;
            preRep.ok = true;
            preRep.eaten = true;
            preRep.composing = !m_bootPreedit.empty();
            preRep.preedit = m_bootPreedit;
            ApplyServerReply(pic, preRep);
        } else {
            m_bootKeys.push_back(BufferedBootKey{ vk, ch, shift, ctrl, alt });
            if (vk == VK_SPACE) {
                m_bootPreedit.push_back(L' ');
            } else if (!ch.empty() && ch[0] >= 0x20) {
                m_bootPreedit += ch;
            }
            ServerReply preRep;
            preRep.ok = true;
            preRep.eaten = true;
            preRep.composing = !m_bootPreedit.empty();
            preRep.preedit = m_bootPreedit;
            ApplyServerReply(pic, preRep);
        }
        *pfEaten = TRUE;
        return S_OK;
    }
    return S_OK;
}

STDMETHODIMP ZimeTextService::OnKeyUp(ITfContext*, WPARAM, LPARAM, BOOL* pfEaten) {
    if (pfEaten) *pfEaten = FALSE;
    return S_OK;
}

STDMETHODIMP ZimeTextService::OnPreservedKey(ITfContext*, REFGUID, BOOL* pfEaten) {
    if (pfEaten) *pfEaten = FALSE;
    return S_OK;
}

void ZimeTextService::ApplyServerReply(ITfContext* pic, const ServerReply& reply) {
    if (!pic) return;
    HRESULT hrSess = S_OK;

    if (reply.commit.has_value()) {
        auto* sess = new (std::nothrow) CommitEditSession(this, pic, *reply.commit);
        if (sess) {
            pic->RequestEditSession(m_clientId, sess, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE, &hrSess);
            sess->Release();
        }
        if (reply.composing) {
            auto* preSess = new (std::nothrow) PreeditEditSession(this, pic, reply.preedit);
            if (preSess) {
                pic->RequestEditSession(m_clientId, preSess, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE, &hrSess);
                preSess->Release();
            }
        }
    } else if (reply.composing) {
        auto* sess = new (std::nothrow) PreeditEditSession(this, pic, reply.preedit);
        if (sess) {
            pic->RequestEditSession(m_clientId, sess, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE, &hrSess);
            sess->Release();
        }
    } else if (m_composition) {
        auto* sess = new (std::nothrow) CancelEditSession(this, pic);
        if (sess) {
            pic->RequestEditSession(m_clientId, sess, TF_ES_ASYNCDONTCARE | TF_ES_READWRITE, &hrSess);
            sess->Release();
        }
    }
}

STDMETHODIMP ZimeTextService::OnCompositionTerminated(TfEditCookie ecWrite, ITfComposition* pComposition) {
    CancelBootBuffer();
    HideOverlayWindow();
    ServerReply rep = m_pipe.SendReset(m_sessionId);
    const bool keepRaw = rep.ok && rep.commit.has_value() && !rep.commit->empty();
    if (pComposition) {
        ITfRange* range = nullptr;
        if (SUCCEEDED(pComposition->GetRange(&range)) && range) {
            ITfContext* ctx = nullptr;
            if (FAILED(range->GetContext(&ctx)) || !ctx) {
                ctx = m_activeContext;
                if (ctx) ctx->AddRef();
            }
            if (ctx) {
                ClearDisplayAttr(ctx, ecWrite, range);
            }
            HRESULT hrSet = E_FAIL;
            if (keepRaw) {
                hrSet = range->SetText(ecWrite, 0, rep.commit->c_str(), static_cast<LONG>(rep.commit->size()));
            } else {
                hrSet = range->SetText(ecWrite, 0, L"", 0);
            }
            if (SUCCEEDED(hrSet) && ctx) {
                range->Collapse(ecWrite, keepRaw ? TF_ANCHOR_END : TF_ANCHOR_START);
                TF_SELECTION sel{};
                sel.range = range;
                sel.style.ase = TF_AE_NONE;
                sel.style.fInterimChar = FALSE;
                ctx->SetSelection(ecWrite, 1, &sel);
            }
            if (ctx) ctx->Release();
            range->Release();
        }
    }
    SetComposition(nullptr);
    return S_OK;
}

// ITfDisplayAttributeProvider
STDMETHODIMP ZimeTextService::EnumDisplayAttributeInfo(IEnumTfDisplayAttributeInfo** ppEnum) {
    if (!ppEnum) return E_INVALIDARG;
    *ppEnum = new (std::nothrow) ZimeEnumDisplayAttributeInfo();
    return *ppEnum ? S_OK : E_OUTOFMEMORY;
}

STDMETHODIMP ZimeTextService::GetDisplayAttributeInfo(REFGUID guid, ITfDisplayAttributeInfo** ppInfo) {
    if (!ppInfo) return E_INVALIDARG;
    *ppInfo = nullptr;
    if (IsEqualGUID(guid, GUID_ZimeDisplayAttrInput)) {
        *ppInfo = new (std::nothrow) ZimeDisplayAttributeInfo();
        return *ppInfo ? S_OK : E_OUTOFMEMORY;
    }
    return E_INVALIDARG;
}

// ITfCompartmentEventSink
STDMETHODIMP ZimeTextService::OnChange(REFGUID /*rguid*/) {
    if (!m_threadMgr) return S_OK;
    ITfDocumentMgr* docMgr = nullptr;
    const bool hasDoc = SUCCEEDED(m_threadMgr->GetFocus(&docMgr)) && docMgr != nullptr;
    const bool docDisabled = !hasDoc || IsDocumentDisabled(docMgr);
    if (docDisabled || !IsKeyboardOpen()) {
        if (docMgr) docMgr->Release();
        HandleContextDisabled(docDisabled);
        return S_OK;
    }
    OnSetFocus(docMgr, nullptr);
    docMgr->Release();
    return S_OK;
}

void ZimeTextService::SyncPassthroughState(bool passthrough) {
    if (m_langBarItem) {
        m_langBarItem->SetPassthrough(passthrough);
    }
}

void ZimeTextService::SyncDisabledState(bool disabled) {
    if (m_langBarItem) {
        m_langBarItem->SetDisabled(disabled);
    }
}

void ZimeTextService::TriggerMenuAction(const std::string& action) {
    m_pipe.SendMenuAction(action);
}

void ZimeTextService::TogglePassthrough() {
    ServerReply rep = m_pipe.SendTogglePassthrough(m_sessionId);
    if (rep.ok) {
        SyncPassthroughState(rep.passthrough);
    }
}

#include "langbar.h"
#include "globals.h"
#include "resource.h"
#include "text_service.h"
#include <oleauto.h>
#include <olectl.h>
#include <strsafe.h>

constexpr DWORD kLangBarSinkCookie = 0x5A494D45;

// Microsoft standard GUID_LBI_INPUTMODE ({2C77A81E-41CC-4178-A3A7-5F8A987568E6}):
// Required on Windows 8/10/11 so Explorer displays ZIME in the fixed Taskbar Input Indicator
// (only visible when ZIME is active, non-draggable, just like Microsoft Pinyin & Weasel).
constexpr GUID kGuidLbiInputMode = {
    0x2c77a81e, 0x41cc, 0x4178, { 0xa3, 0xa7, 0x5f, 0x8a, 0x98, 0x75, 0x68, 0xe6 }
};

ZimeLangBarItem::ZimeLangBarItem(ZimeTextService* service) : m_service(service) {
    DllAddRef();
    m_info.clsidService = CLSID_ZimeTextService;
    m_info.guidItem = kGuidLbiInputMode;
    m_info.dwStyle = TF_LBI_STYLE_BTN_BUTTON | TF_LBI_STYLE_SHOWNINTRAY;
    m_info.ulSort = 0;
    StringCchCopyW(m_info.szDescription, ARRAYSIZE(m_info.szDescription), L"ZIME 输入法");
}

ZimeLangBarItem::~ZimeLangBarItem() {
    if (m_sink) {
        m_sink->Release();
        m_sink = nullptr;
    }
    DllRelease();
}

void ZimeLangBarItem::DetachService() {
    m_service = nullptr;
}

void ZimeLangBarItem::SetPassthrough(bool passthrough) {
    if (m_passthrough == passthrough) {
        return;
    }
    m_passthrough = passthrough;
    if (m_sink) {
        m_sink->OnUpdate(TF_LBI_ICON | TF_LBI_TOOLTIP);
    }
}

void ZimeLangBarItem::SetDisabled(bool disabled) {
    if (m_disabled == disabled) {
        return;
    }
    m_disabled = disabled;
    if (m_sink) {
        m_sink->OnUpdate(TF_LBI_STATUS | TF_LBI_ICON | TF_LBI_TOOLTIP);
    }
}

STDMETHODIMP ZimeLangBarItem::QueryInterface(REFIID riid, void** ppvObj) {
    if (!ppvObj) return E_INVALIDARG;
    *ppvObj = nullptr;
    if (IsEqualIID(riid, IID_IUnknown) ||
        IsEqualIID(riid, IID_ITfLangBarItem) ||
        IsEqualIID(riid, IID_ITfLangBarItemButton)) {
        *ppvObj = static_cast<ITfLangBarItemButton*>(this);
        AddRef();
        return S_OK;
    }
    if (IsEqualIID(riid, IID_ITfSource)) {
        *ppvObj = static_cast<ITfSource*>(this);
        AddRef();
        return S_OK;
    }
    return E_NOINTERFACE;
}

STDMETHODIMP_(ULONG) ZimeLangBarItem::AddRef() {
    return static_cast<ULONG>(m_ref.fetch_add(1) + 1);
}

STDMETHODIMP_(ULONG) ZimeLangBarItem::Release() {
    LONG r = m_ref.fetch_sub(1) - 1;
    if (r == 0) delete this;
    return static_cast<ULONG>(r);
}

STDMETHODIMP ZimeLangBarItem::GetInfo(TF_LANGBARITEMINFO* pInfo) {
    if (!pInfo) return E_INVALIDARG;
    *pInfo = m_info;
    return S_OK;
}

STDMETHODIMP ZimeLangBarItem::GetStatus(DWORD* pdwStatus) {
    if (!pdwStatus) return E_INVALIDARG;
    *pdwStatus = m_disabled ? TF_LBI_STATUS_DISABLED : 0;
    return S_OK;
}

STDMETHODIMP ZimeLangBarItem::Show(BOOL /*fShow*/) {
    return S_OK;
}

STDMETHODIMP ZimeLangBarItem::GetTooltipString(BSTR* pbstrToolTip) {
    if (!pbstrToolTip) return E_INVALIDARG;
    const wchar_t* tip = m_disabled
        ? L"ZIME 输入法（当前输入框已禁用或处于密码框）"
        : (m_passthrough
            ? L"ZIME 输入法（直出模式）- 左键切换，右键菜单"
            : L"ZIME 无模式智能输入法 - 左键切换，右键菜单");
    *pbstrToolTip = SysAllocString(tip);
    return *pbstrToolTip ? S_OK : E_OUTOFMEMORY;
}

STDMETHODIMP ZimeLangBarItem::OnClick(TfLBIClick click, POINT /*pt*/, const RECT* /*prcArea*/) {
    if (!m_service) return S_OK;
    if (click == TF_LBI_CLK_LEFT) {
        m_service->TogglePassthrough();
    } else if (click == TF_LBI_CLK_RIGHT) {
        // Delegate right-click popup menu to zime-server.exe so it works cleanly
        // across Win32, UWP/AppContainer (Win11 Notepad/Edge), and Explorer taskbar.
        m_service->TriggerMenuAction("popup_menu");
    }
    return S_OK;
}

STDMETHODIMP ZimeLangBarItem::InitMenu(ITfMenu* pMenu) {
    if (!pMenu) return E_INVALIDARG;
    // Right-click menu with strictly the 2 requested options: 设置 and 软键盘
    const wchar_t* kSettings = L"设置";
    const wchar_t* kSoftKb   = L"软键盘";
    pMenu->AddMenuItem(IDM_ZIME_SETTINGS, 0, nullptr, nullptr, kSettings, lstrlenW(kSettings), nullptr);
    pMenu->AddMenuItem(IDM_ZIME_SOFTKB,   0, nullptr, nullptr, kSoftKb,   lstrlenW(kSoftKb),   nullptr);
    return S_OK;
}

STDMETHODIMP ZimeLangBarItem::OnMenuSelect(UINT wID) {
    if (!m_service) return S_OK;
    if (wID == IDM_ZIME_SETTINGS) {
        m_service->TriggerMenuAction("settings");
    } else if (wID == IDM_ZIME_SOFTKB) {
        m_service->TriggerMenuAction("soft_keyboard");
    }
    return S_OK;
}

STDMETHODIMP ZimeLangBarItem::GetIcon(HICON* phIcon) {
    if (!phIcon) return E_INVALIDARG;
    const UINT resId = m_passthrough ? IDI_ZIME_EN_ICON : IDI_ZIME_ICON;
    *phIcon = static_cast<HICON>(LoadImageW(
        g_hInst,
        MAKEINTRESOURCEW(resId),
        IMAGE_ICON,
        GetSystemMetrics(SM_CXSMICON),
        GetSystemMetrics(SM_CYSMICON),
        LR_DEFAULTCOLOR));
    return *phIcon ? S_OK : E_FAIL;
}

STDMETHODIMP ZimeLangBarItem::GetText(BSTR* pbstrText) {
    if (!pbstrText) return E_INVALIDARG;
    *pbstrText = SysAllocString(L"ZIME");
    return *pbstrText ? S_OK : E_OUTOFMEMORY;
}

STDMETHODIMP ZimeLangBarItem::AdviseSink(REFIID riid, IUnknown* punk, DWORD* pdwCookie) {
    if (!IsEqualIID(riid, IID_ITfLangBarItemSink)) return CONNECT_E_CANNOTCONNECT;
    if (m_sink) return CONNECT_E_ADVISELIMIT;
    if (FAILED(punk->QueryInterface(IID_ITfLangBarItemSink, reinterpret_cast<void**>(&m_sink)))) {
        return E_INVALIDARG;
    }
    if (pdwCookie) *pdwCookie = kLangBarSinkCookie;
    return S_OK;
}

STDMETHODIMP ZimeLangBarItem::UnadviseSink(DWORD dwCookie) {
    if (dwCookie != kLangBarSinkCookie || !m_sink) return CONNECT_E_NOCONNECTION;
    m_sink->Release();
    m_sink = nullptr;
    return S_OK;
}

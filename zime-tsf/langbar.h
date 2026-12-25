#pragma once

#include <windows.h>
#include <msctf.h>
#include <atomic>

class ZimeTextService;

class ZimeLangBarItem : public ITfLangBarItemButton, public ITfSource {
public:
    explicit ZimeLangBarItem(ZimeTextService* service);
    ~ZimeLangBarItem();

    // IUnknown
    STDMETHODIMP QueryInterface(REFIID riid, void** ppvObj) override;
    STDMETHODIMP_(ULONG) AddRef() override;
    STDMETHODIMP_(ULONG) Release() override;

    // ITfLangBarItem
    STDMETHODIMP GetInfo(TF_LANGBARITEMINFO* pInfo) override;
    STDMETHODIMP GetStatus(DWORD* pdwStatus) override;
    STDMETHODIMP Show(BOOL fShow) override;
    STDMETHODIMP GetTooltipString(BSTR* pbstrToolTip) override;

    // ITfLangBarItemButton
    STDMETHODIMP OnClick(TfLBIClick click, POINT pt, const RECT* prcArea) override;
    STDMETHODIMP InitMenu(ITfMenu* pMenu) override;
    STDMETHODIMP OnMenuSelect(UINT wID) override;
    STDMETHODIMP GetIcon(HICON* phIcon) override;
    STDMETHODIMP GetText(BSTR* pbstrText) override;

    // ITfSource
    STDMETHODIMP AdviseSink(REFIID riid, IUnknown* punk, DWORD* pdwCookie) override;
    STDMETHODIMP UnadviseSink(DWORD dwCookie) override;

    void DetachService();
    void SetPassthrough(bool passthrough);
    void SetDisabled(bool disabled);

private:
    std::atomic<LONG> m_ref{ 1 };
    ZimeTextService* m_service = nullptr;
    ITfLangBarItemSink* m_sink = nullptr;
    TF_LANGBARITEMINFO m_info{};
    bool m_passthrough = false;
    bool m_disabled = false;
};

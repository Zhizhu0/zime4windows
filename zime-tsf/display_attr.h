#pragma once

#include <windows.h>
#include <msctf.h>
#include <atomic>

class ZimeDisplayAttributeInfo : public ITfDisplayAttributeInfo {
public:
    ZimeDisplayAttributeInfo();
    ~ZimeDisplayAttributeInfo();

    // IUnknown
    STDMETHODIMP QueryInterface(REFIID riid, void** ppvObj) override;
    STDMETHODIMP_(ULONG) AddRef() override;
    STDMETHODIMP_(ULONG) Release() override;

    // ITfDisplayAttributeInfo
    STDMETHODIMP GetGUID(GUID* pguid) override;
    STDMETHODIMP GetDescription(BSTR* pbstrDesc) override;
    STDMETHODIMP GetAttributeInfo(TF_DISPLAYATTRIBUTE* pda) override;
    STDMETHODIMP SetAttributeInfo(const TF_DISPLAYATTRIBUTE* pda) override;
    STDMETHODIMP Reset() override;

private:
    std::atomic<LONG> m_ref{ 1 };
    TF_DISPLAYATTRIBUTE m_attr{};
};

class ZimeEnumDisplayAttributeInfo : public IEnumTfDisplayAttributeInfo {
public:
    ZimeEnumDisplayAttributeInfo();
    ~ZimeEnumDisplayAttributeInfo();

    // IUnknown
    STDMETHODIMP QueryInterface(REFIID riid, void** ppvObj) override;
    STDMETHODIMP_(ULONG) AddRef() override;
    STDMETHODIMP_(ULONG) Release() override;

    // IEnumTfDisplayAttributeInfo
    STDMETHODIMP Clone(IEnumTfDisplayAttributeInfo** ppEnum) override;
    STDMETHODIMP Next(ULONG ulCount, ITfDisplayAttributeInfo** rgInfo, ULONG* pcFetched) override;
    STDMETHODIMP Reset() override;
    STDMETHODIMP Skip(ULONG ulCount) override;

private:
    std::atomic<LONG> m_ref{ 1 };
    ULONG m_index = 0;
};

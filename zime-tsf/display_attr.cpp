#include "display_attr.h"
#include "globals.h"
#include <oleauto.h>

ZimeDisplayAttributeInfo::ZimeDisplayAttributeInfo() {
    DllAddRef();
    Reset();
}

ZimeDisplayAttributeInfo::~ZimeDisplayAttributeInfo() {
    DllRelease();
}

STDMETHODIMP ZimeDisplayAttributeInfo::QueryInterface(REFIID riid, void** ppvObj) {
    if (!ppvObj) return E_INVALIDARG;
    *ppvObj = nullptr;
    if (IsEqualIID(riid, IID_IUnknown) || IsEqualIID(riid, IID_ITfDisplayAttributeInfo)) {
        *ppvObj = static_cast<ITfDisplayAttributeInfo*>(this);
        AddRef();
        return S_OK;
    }
    return E_NOINTERFACE;
}

STDMETHODIMP_(ULONG) ZimeDisplayAttributeInfo::AddRef() {
    return static_cast<ULONG>(m_ref.fetch_add(1) + 1);
}

STDMETHODIMP_(ULONG) ZimeDisplayAttributeInfo::Release() {
    LONG r = m_ref.fetch_sub(1) - 1;
    if (r == 0) delete this;
    return static_cast<ULONG>(r);
}

STDMETHODIMP ZimeDisplayAttributeInfo::GetGUID(GUID* pguid) {
    if (!pguid) return E_INVALIDARG;
    *pguid = GUID_ZimeDisplayAttrInput;
    return S_OK;
}

STDMETHODIMP ZimeDisplayAttributeInfo::GetDescription(BSTR* pbstrDesc) {
    if (!pbstrDesc) return E_INVALIDARG;
    *pbstrDesc = SysAllocString(L"ZIME Input Composition");
    return *pbstrDesc ? S_OK : E_OUTOFMEMORY;
}

STDMETHODIMP ZimeDisplayAttributeInfo::GetAttributeInfo(TF_DISPLAYATTRIBUTE* pda) {
    if (!pda) return E_INVALIDARG;
    *pda = m_attr;
    return S_OK;
}

STDMETHODIMP ZimeDisplayAttributeInfo::SetAttributeInfo(const TF_DISPLAYATTRIBUTE* pda) {
    if (!pda) return E_INVALIDARG;
    m_attr = *pda;
    return S_OK;
}

STDMETHODIMP ZimeDisplayAttributeInfo::Reset() {
    m_attr.crText.type = TF_CT_NONE;
    m_attr.crBk.type = TF_CT_NONE;
    m_attr.lsStyle = TF_LS_DOT;
    m_attr.fBoldLine = FALSE;
    m_attr.crLine.type = TF_CT_COLORREF;
    m_attr.crLine.cr = RGB(79, 70, 229); // Indigo composition underline
    m_attr.bAttr = TF_ATTR_INPUT;
    return S_OK;
}

// Enumerator
ZimeEnumDisplayAttributeInfo::ZimeEnumDisplayAttributeInfo() {
    DllAddRef();
}

ZimeEnumDisplayAttributeInfo::~ZimeEnumDisplayAttributeInfo() {
    DllRelease();
}

STDMETHODIMP ZimeEnumDisplayAttributeInfo::QueryInterface(REFIID riid, void** ppvObj) {
    if (!ppvObj) return E_INVALIDARG;
    *ppvObj = nullptr;
    if (IsEqualIID(riid, IID_IUnknown) || IsEqualIID(riid, IID_IEnumTfDisplayAttributeInfo)) {
        *ppvObj = static_cast<IEnumTfDisplayAttributeInfo*>(this);
        AddRef();
        return S_OK;
    }
    return E_NOINTERFACE;
}

STDMETHODIMP_(ULONG) ZimeEnumDisplayAttributeInfo::AddRef() {
    return static_cast<ULONG>(m_ref.fetch_add(1) + 1);
}

STDMETHODIMP_(ULONG) ZimeEnumDisplayAttributeInfo::Release() {
    LONG r = m_ref.fetch_sub(1) - 1;
    if (r == 0) delete this;
    return static_cast<ULONG>(r);
}

STDMETHODIMP ZimeEnumDisplayAttributeInfo::Clone(IEnumTfDisplayAttributeInfo** ppEnum) {
    if (!ppEnum) return E_INVALIDARG;
    auto* cloned = new (std::nothrow) ZimeEnumDisplayAttributeInfo();
    if (!cloned) return E_OUTOFMEMORY;
    cloned->m_index = m_index;
    *ppEnum = cloned;
    return S_OK;
}

STDMETHODIMP ZimeEnumDisplayAttributeInfo::Next(ULONG ulCount, ITfDisplayAttributeInfo** rgInfo, ULONG* pcFetched) {
    if (pcFetched) *pcFetched = 0;
    if (!rgInfo && ulCount > 0) return E_INVALIDARG;
    ULONG fetched = 0;
    if (ulCount > 0 && m_index == 0) {
        rgInfo[0] = new (std::nothrow) ZimeDisplayAttributeInfo();
        if (!rgInfo[0]) return E_OUTOFMEMORY;
        m_index = 1;
        fetched = 1;
    }
    if (pcFetched) *pcFetched = fetched;
    return (fetched == ulCount) ? S_OK : S_FALSE;
}

STDMETHODIMP ZimeEnumDisplayAttributeInfo::Reset() {
    m_index = 0;
    return S_OK;
}

STDMETHODIMP ZimeEnumDisplayAttributeInfo::Skip(ULONG ulCount) {
    if (ulCount > 0 && m_index == 0) {
        m_index = 1;
        return (ulCount == 1) ? S_OK : S_FALSE;
    }
    return (ulCount == 0) ? S_OK : S_FALSE;
}

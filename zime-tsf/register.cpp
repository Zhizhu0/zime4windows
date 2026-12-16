#include "register.h"
#include "globals.h"
#include "resource.h"

#include <msctf.h>
#include <objbase.h>
#include <strsafe.h>

namespace {

constexpr wchar_t kImeDesc[] = L"ZIME 无模式智能输入法";
constexpr wchar_t kZimeLayoutOrTipId[] =
    L"0804:{7B84F2C1-4E93-4D6A-9A2E-5C1F8B7D3E10}{7B84F2C1-4E93-4D6A-9A2E-5C1F8B7D3E11}";

constexpr DWORD kIlotUninstall = 0x00000001;

using PfnInstallLayoutOrTip = BOOL(WINAPI*)(LPCWSTR psz, DWORD dwFlags);
using PfnInstallLayoutOrTipUserReg = BOOL(WINAPI*)(
    LPCWSTR pszUserReg,
    LPCWSTR pszSystemReg,
    LPCWSTR pszSoftwareReg,
    LPCWSTR psz,
    DWORD dwFlags);

// Register or unregister the TIP in the Windows 8/10/11 per-user language profile
// (HKCU\Control Panel\International\User Profile\zh-Hans-CN & CTF SortOrder) so it
// survives system reboots and appears reliably in Win+Space / Settings.
void SyncUserLayoutOrTip(bool install) {
    HMODULE hInput = LoadLibraryW(L"input.dll");
    if (!hInput) return;

    const DWORD flags = install ? 0 : kIlotUninstall;
    bool ok = false;
    if (auto pfn = reinterpret_cast<PfnInstallLayoutOrTip>(
            GetProcAddress(hInput, "InstallLayoutOrTip"))) {
        ok = (pfn(kZimeLayoutOrTipId, flags) != FALSE);
    }
    if (!ok) {
        if (auto pfnUser = reinterpret_cast<PfnInstallLayoutOrTipUserReg>(
                GetProcAddress(hInput, "InstallLayoutOrTipUserReg"))) {
            pfnUser(nullptr, nullptr, nullptr, kZimeLayoutOrTipId, flags);
        }
    }
    FreeLibrary(hInput);
}

// Categories required for full Windows 11 Desktop + UWP/AppContainer + Taskbar Systray + Composition Underline support
const GUID kCategories[] = {
    GUID_TFCAT_TIP_KEYBOARD,
    GUID_TFCAT_TIPCAP_SECUREMODE,
    GUID_TFCAT_TIPCAP_UIELEMENTENABLED,
    GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT,
    GUID_TFCAT_TIPCAP_COMLESS,
    GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
    GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT,
    GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
};

bool FormatGuid(REFGUID guid, wchar_t* out, size_t count) {
    return StringFromGUID2(guid, out, static_cast<int>(count)) > 0;
}

HRESULT RegisterComClsid(const wchar_t* dllPath) {
    wchar_t clsidStr[64] = {};
    if (!FormatGuid(CLSID_ZimeTextService, clsidStr, ARRAYSIZE(clsidStr))) return E_FAIL;

    wchar_t keyPath[128] = {};
    StringCchPrintfW(keyPath, ARRAYSIZE(keyPath), L"CLSID\\%s", clsidStr);

    HKEY hKey = nullptr;
    LONG rc = RegCreateKeyExW(HKEY_CLASSES_ROOT, keyPath, 0, nullptr, REG_OPTION_NON_VOLATILE,
                              KEY_WRITE, nullptr, &hKey, nullptr);
    if (rc != ERROR_SUCCESS) return HRESULT_FROM_WIN32(rc);

    RegSetValueExW(hKey, nullptr, 0, REG_SZ,
                   reinterpret_cast<const BYTE*>(kImeDesc),
                   static_cast<DWORD>((lstrlenW(kImeDesc) + 1) * sizeof(wchar_t)));

    HKEY hInproc = nullptr;
    rc = RegCreateKeyExW(hKey, L"InprocServer32", 0, nullptr, REG_OPTION_NON_VOLATILE,
                         KEY_WRITE, nullptr, &hInproc, nullptr);
    if (rc == ERROR_SUCCESS) {
        RegSetValueExW(hInproc, nullptr, 0, REG_SZ,
                       reinterpret_cast<const BYTE*>(dllPath),
                       static_cast<DWORD>((lstrlenW(dllPath) + 1) * sizeof(wchar_t)));
        const wchar_t* model = L"Apartment";
        RegSetValueExW(hInproc, L"ThreadingModel", 0, REG_SZ,
                       reinterpret_cast<const BYTE*>(model),
                       static_cast<DWORD>((lstrlenW(model) + 1) * sizeof(wchar_t)));
        RegCloseKey(hInproc);
    }
    RegCloseKey(hKey);
    return HRESULT_FROM_WIN32(rc);
}

void UnregisterComClsid() {
    wchar_t clsidStr[64] = {};
    if (!FormatGuid(CLSID_ZimeTextService, clsidStr, ARRAYSIZE(clsidStr))) return;
    wchar_t keyPath[128] = {};
    StringCchPrintfW(keyPath, ARRAYSIZE(keyPath), L"CLSID\\%s", clsidStr);
    RegDeleteTreeW(HKEY_CLASSES_ROOT, keyPath);
}

HRESULT RegisterProfiles(const wchar_t* dllPath) {
    ITfInputProcessorProfileMgr* profMgr = nullptr;
    HRESULT hr = CoCreateInstance(CLSID_TF_InputProcessorProfiles, nullptr, CLSCTX_INPROC_SERVER,
                                  IID_ITfInputProcessorProfileMgr, reinterpret_cast<void**>(&profMgr));
    if (FAILED(hr) || !profMgr) return hr;

    hr = profMgr->RegisterProfile(
        CLSID_ZimeTextService,
        ZIME_LANGID,
        GUID_ZimeProfile,
        kImeDesc,
        static_cast<ULONG>(lstrlenW(kImeDesc)),
        dllPath,
        static_cast<ULONG>(lstrlenW(dllPath)),
        0, // first icon resource in DLL (IDI_ZIME_ICON)
        nullptr,
        0,
        TRUE,
        0);

    profMgr->Release();
    return hr;
}

void UnregisterProfiles() {
    ITfInputProcessorProfileMgr* profMgr = nullptr;
    if (SUCCEEDED(CoCreateInstance(CLSID_TF_InputProcessorProfiles, nullptr, CLSCTX_INPROC_SERVER,
                                   IID_ITfInputProcessorProfileMgr, reinterpret_cast<void**>(&profMgr))) && profMgr) {
        profMgr->UnregisterProfile(CLSID_ZimeTextService, ZIME_LANGID, GUID_ZimeProfile, 0);
        profMgr->Release();
    }
}

HRESULT RegisterCategories() {
    ITfCategoryMgr* catMgr = nullptr;
    HRESULT hr = CoCreateInstance(CLSID_TF_CategoryMgr, nullptr, CLSCTX_INPROC_SERVER,
                                  IID_ITfCategoryMgr, reinterpret_cast<void**>(&catMgr));
    if (FAILED(hr) || !catMgr) return hr;

    for (const auto& cat : kCategories) {
        hr = catMgr->RegisterCategory(CLSID_ZimeTextService, cat, CLSID_ZimeTextService);
        if (FAILED(hr)) break;
    }
    catMgr->Release();
    return hr;
}

void UnregisterCategories() {
    ITfCategoryMgr* catMgr = nullptr;
    if (SUCCEEDED(CoCreateInstance(CLSID_TF_CategoryMgr, nullptr, CLSCTX_INPROC_SERVER,
                                   IID_ITfCategoryMgr, reinterpret_cast<void**>(&catMgr))) && catMgr) {
        for (const auto& cat : kCategories) {
            catMgr->UnregisterCategory(CLSID_ZimeTextService, cat, CLSID_ZimeTextService);
        }
        catMgr->Release();
    }
}

} // namespace

HRESULT RegisterServer() {
    wchar_t dllPath[MAX_PATH] = {};
    if (!GetModuleFileNameW(g_hInst, dllPath, MAX_PATH)) {
        return HRESULT_FROM_WIN32(GetLastError());
    }

    HRESULT hr = RegisterComClsid(dllPath);
    if (FAILED(hr)) return hr;

    hr = RegisterProfiles(dllPath);
    if (FAILED(hr)) return hr;

    hr = RegisterCategories();
    if (FAILED(hr)) return hr;

    SyncUserLayoutOrTip(true);
    return S_OK;
}

HRESULT UnregisterServer() {
    SyncUserLayoutOrTip(false);
    UnregisterCategories();
    UnregisterProfiles();
    UnregisterComClsid();
    return S_OK;
}

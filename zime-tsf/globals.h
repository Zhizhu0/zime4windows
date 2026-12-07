#pragma once

#include <windows.h>
#include <msctf.h>
#include <atomic>

// Custom message posted by zime-server.exe when async UI actions (soft keyboard / candidate click) need TSF sync
constexpr UINT WM_ZIME_SYNC = WM_APP + 0x412;

// Language bar right-click menu IDs (only 2 items: 设置, 软键盘)
constexpr UINT IDM_ZIME_SETTINGS = 1;
constexpr UINT IDM_ZIME_SOFTKB   = 2;

// Chinese (Simplified, PRC)
constexpr LANGID ZIME_LANGID = MAKELANGID(LANG_CHINESE, SUBLANG_CHINESE_SIMPLIFIED);

// {7B84F2C1-4E93-4D6A-9A2E-5C1F8B7D3E10}
extern const CLSID CLSID_ZimeTextService;

// {7B84F2C1-4E93-4D6A-9A2E-5C1F8B7D3E11}
extern const GUID GUID_ZimeProfile;

// {7B84F2C1-4E93-4D6A-9A2E-5C1F8B7D3E12}
extern const GUID GUID_ZimeLangBarItem;

// {7B84F2C1-4E93-4D6A-9A2E-5C1F8B7D3E13}
extern const GUID GUID_ZimeDisplayAttrInput;

extern HINSTANCE g_hInst;
extern std::atomic<LONG> g_dllRefCount;

void DllAddRef();
void DllRelease();

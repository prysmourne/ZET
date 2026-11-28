// The elevated process owns one local software display. It accepts no file paths
// or driver commands. All network, capture and input code runs in the ordinary Zet process.
#define WIN32_LEAN_AND_MEAN
#ifndef UNICODE
#define UNICODE
#endif
#ifndef _UNICODE
#define _UNICODE
#endif
#define _WIN32_WINNT 0x0a00
#include <windows.h>
#include <rpc.h>
#include <sddl.h>
#include <setupapi.h>
#include <string.h>
#include <strsafe.h>
#include <wchar.h>

#ifdef _MSC_VER
#include <swdevice.h>
#else
// mingw-w64 14 lacks the Software Device API declarations. These are the
// Windows SDK's x64 swdevicedef.h layout and swdevice.h callback ABI.
typedef HANDLE HSWDEVICE;
typedef struct {
    ULONG cbSize;
    PCWSTR pszInstanceId, pszzHardwareIds, pszzCompatibleIds;
    const GUID *pContainerId;
    ULONG CapabilityFlags;
    PCWSTR pszDeviceDescription, pszDeviceLocation;
    const SECURITY_DESCRIPTOR *pSecurityDescriptor;
} SW_DEVICE_CREATE_INFO;
typedef void (WINAPI *SW_DEVICE_CREATE_CALLBACK)(HSWDEVICE, HRESULT, void *, PCWSTR);
#define SWDeviceCapabilitiesRemovable 1
#define SWDeviceCapabilitiesDriverRequired 8
_Static_assert(sizeof(SW_DEVICE_CREATE_INFO) == 72, "Unexpected x64 SW_DEVICE_CREATE_INFO layout");
#endif

typedef BOOL (WINAPI *CopyInf)(PCWSTR, PCWSTR, DWORD, DWORD, PWSTR, DWORD, PDWORD, PWSTR *);
typedef HRESULT (WINAPI *CreateDevice)(PCWSTR, PCWSTR, const SW_DEVICE_CREATE_INFO *,
    ULONG, const void *, SW_DEVICE_CREATE_CALLBACK, void *, HSWDEVICE *);
typedef void (WINAPI *CloseDevice)(HSWDEVICE);

static const WCHAR *const driver_files[] = {L"MttVDD.inf", L"MttVDD.dll", L"mttvdd.cat"};

static DWORD winerr(HRESULT hr) {
    return HRESULT_FACILITY(hr) == FACILITY_WIN32 ? HRESULT_CODE(hr) : (DWORD)hr;
}

static BOOL same_text(PCWSTR a, PCWSTR b) {
    return CompareStringOrdinal(a, -1, b, -1, TRUE) == CSTR_EQUAL;
}

static BOOL request_valid(PCWSTR process_id, PCWSTR token, DWORD *pid, GUID *container) {
    // Fixed-format fields also keep the event and staging names in their namespaces.
    if (!process_id[0] || wcslen(token) != 36) return FALSE;
    ULONG value = 0;
    for (PCWSTR p = process_id; *p; ++p) {
        if (*p < L'0' || *p > L'9') return FALSE;
        ULONG digit = (ULONG)(*p - L'0');
        if (value > (MAXDWORD - digit) / 10) return FALSE;
        value = value * 10 + digit;
    }
    for (int i = 0; i < 36; ++i) {
        WCHAR c = token[i];
        if (i == 8 || i == 13 || i == 18 || i == 23) {
            if (c != L'-') return FALSE;
        } else if (!((c >= L'0' && c <= L'9') || (c >= L'a' && c <= L'f'))) {
            return FALSE;
        }
    }
    *pid = value;
    return value && UuidFromStringW((RPC_WSTR)token, container) == RPC_S_OK;
}

static DWORD check_host(HANDLE host, DWORD pid) {
    DWORD host_session, own_session;
    if (!ProcessIdToSessionId(pid, &host_session) ||
        !ProcessIdToSessionId(GetCurrentProcessId(), &own_session)) return GetLastError();
    if (host_session != own_session) return ERROR_ACCESS_DENIED;

    WCHAR path[32768], host_path[32768];
    DWORD size = ARRAYSIZE(host_path);
    if (!QueryFullProcessImageNameW(host, 0, host_path, &size)) return GetLastError();
    DWORD len = GetModuleFileNameW(NULL, path, ARRAYSIZE(path));
    if (!len) return GetLastError();
    if (len == ARRAYSIZE(path)) return ERROR_INSUFFICIENT_BUFFER;
    static const WCHAR suffix[] = L"\\virtual-display\\ZetDisplay.exe";
    if (len < ARRAYSIZE(suffix)-1 || !same_text(path + len-(ARRAYSIZE(suffix)-1), suffix))
        return ERROR_BAD_PATHNAME;
    wcscpy_s(path + len-(ARRAYSIZE(suffix)-1), ARRAYSIZE(suffix), L"\\Zet.exe");
    return same_text(path, host_path) ? ERROR_SUCCESS : ERROR_ACCESS_DENIED;
}

static DWORD write_resource(WORD id, PCWSTR path) {
    HRSRC src = FindResourceW(NULL, MAKEINTRESOURCEW(id), RT_RCDATA);
    if (!src) return GetLastError();
    HGLOBAL loaded = LoadResource(NULL, src);
    if (!loaded) return GetLastError();
    const void *bytes = LockResource(loaded);
    DWORD size = SizeofResource(NULL, src);
    if (!bytes || !size) return ERROR_RESOURCE_DATA_NOT_FOUND;
    HANDLE file = CreateFileW(path, GENERIC_WRITE, 0, NULL, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, NULL);
    if (file == INVALID_HANDLE_VALUE) return GetLastError();
    DWORD written;
    DWORD err = !WriteFile(file, bytes, size, &written, NULL) ? GetLastError() :
        (written == size ? ERROR_SUCCESS : ERROR_WRITE_FAULT);
    CloseHandle(file);
    return err;
}

static DWORD stage_signed_package(PCWSTR token) {
    // Use the system Temp directory and a private, non-existing child, never the
    // caller's TEMP or working directory. A pre-existing name is a hard error.
    WCHAR windows[MAX_PATH], folder[MAX_PATH], path[MAX_PATH];
    UINT n = GetWindowsDirectoryW(windows, ARRAYSIZE(windows));
    if (!n) return GetLastError();
    if (n >= ARRAYSIZE(windows) || FAILED(StringCchPrintfW(folder, ARRAYSIZE(folder),
            L"%ls\\Temp\\ZetDisplay-%ls", windows, token))) return ERROR_FILENAME_EXCED_RANGE;
    PSECURITY_DESCRIPTOR security = NULL;
    if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(
            L"D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)", SDDL_REVISION_1, &security, NULL))
        return GetLastError();
    SECURITY_ATTRIBUTES sa = {sizeof(sa), security, FALSE};
    DWORD err = CreateDirectoryW(folder, &sa) ? ERROR_SUCCESS : GetLastError();
    LocalFree(security);
    if (err) return err;

    HANDLE dir = CreateFileW(folder, FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE,
        NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, NULL);
    if (dir == INVALID_HANDLE_VALUE) {
        err = GetLastError();
        RemoveDirectoryW(folder);
        return err;
    }
    BY_HANDLE_FILE_INFORMATION info;
    if (!GetFileInformationByHandle(dir, &info)) err = GetLastError();
    else if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) err = ERROR_ACCESS_DENIED;

    unsigned count = 0;
    for (; !err && count < ARRAYSIZE(driver_files); ++count) {
        if (FAILED(StringCchPrintfW(path, ARRAYSIZE(path), L"%ls\\%ls", folder, driver_files[count]))) {
            err = ERROR_FILENAME_EXCED_RANGE;
            break;
        }
        err = write_resource((WORD)(101 + count), path);
    }
    if (!err) {
        HMODULE setupapi = LoadLibraryExW(L"setupapi.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
        if (!setupapi) err = GetLastError();
        else {
            FARPROC proc = GetProcAddress(setupapi, "SetupCopyOEMInfW");
            if (!proc) err = GetLastError();
            else {
                CopyInf copy_inf;
                memcpy(&copy_inf, &proc, sizeof(copy_inf));
                StringCchPrintfW(path, ARRAYSIZE(path), L"%ls\\%ls", folder, driver_files[0]);
                // Stage only. PnP selects the signed package for our own new node.
                if (!copy_inf(path, folder, SPOST_PATH, 0, NULL, 0, NULL, NULL)) err = GetLastError();
            }
            FreeLibrary(setupapi);
        }
    }
    for (unsigned i = 0; i < count; ++i) {
        StringCchPrintfW(path, ARRAYSIZE(path), L"%ls\\%ls", folder, driver_files[i]);
        DeleteFileW(path);
    }
    CloseHandle(dir);
    RemoveDirectoryW(folder);
    return err;
}

typedef struct {
    HANDLE done;
    HRESULT result;
} Creation;

static void WINAPI created(HSWDEVICE device, HRESULT result, void *context, PCWSTR id) {
    (void)device;
    Creation *state = context;
    // PnP may decorate the instance ID. The host resolves the actual monitor
    // through the device's unique container instead of assuming its PnP name.
    state->result = SUCCEEDED(result) && (!id || !*id)
        ? HRESULT_FROM_WIN32(ERROR_INVALID_DATA) : result;
    SetEvent(state->done);
}

static DWORD own_display(HANDLE host, HANDLE stop, HANDLE ready, const GUID *container) {
    HMODULE cfg = LoadLibraryExW(L"cfgmgr32.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!cfg) return GetLastError();
    FARPROC c = GetProcAddress(cfg, "SwDeviceCreate"), d = GetProcAddress(cfg, "SwDeviceClose");
    if (!c || !d) {
        FreeLibrary(cfg);
        return ERROR_PROC_NOT_FOUND;
    }
    CreateDevice create_device;
    CloseDevice close_device;
    memcpy(&create_device, &c, sizeof(create_device));
    memcpy(&close_device, &d, sizeof(close_device));

    Creation state = {CreateEventW(NULL, TRUE, FALSE, NULL), E_PENDING};
    if (!state.done) {
        DWORD err = GetLastError();
        FreeLibrary(cfg);
        return err;
    }
    SW_DEVICE_CREATE_INFO desc = {0};
    desc.cbSize = sizeof(desc);
    desc.pszInstanceId = L"Display";
    desc.pszzHardwareIds = L"MttVDD\0";
    desc.pszDeviceDescription = L"Zet Virtual Display";
    desc.pContainerId = container;
    desc.CapabilityFlags = SWDeviceCapabilitiesRemovable | SWDeviceCapabilitiesDriverRequired;

    HSWDEVICE device = NULL;
    HRESULT hr = create_device(L"ZetVirtualDisplay", L"HTREE\\ROOT\\0", &desc, 0, NULL,
        created, &state, &device);
    DWORD err = 0;
    if (FAILED(hr)) err = winerr(hr);
    else {
        HANDLE wait[] = {stop, host, state.done};
        DWORD index = WaitForMultipleObjects(ARRAYSIZE(wait), wait, FALSE, INFINITE);
        if (index == WAIT_FAILED) err = GetLastError();
        else if (index == WAIT_OBJECT_0 + 2) {
            if (FAILED(state.result)) err = winerr(state.result);
            else if (!SetEvent(ready)) err = GetLastError();
            else if (WaitForMultipleObjects(2, wait, FALSE, INFINITE) == WAIT_FAILED) err = GetLastError();
        }
        // The default SWDeviceLifetimeHandle also unplugs this adapter on crash.
        // SwDeviceClose joins any callback before its stack context is released.
        close_device(device);
    }
    CloseHandle(state.done);
    FreeLibrary(cfg);
    return err;
}

static DWORD run(int argc, WCHAR **argv) {
    DWORD pid;
    GUID container;
    if (argc != 3 || !request_valid(argv[1], argv[2], &pid, &container)) return ERROR_INVALID_PARAMETER;
    if (!SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)) return GetLastError();
    HANDLE host = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!host) return GetLastError();
    DWORD err = check_host(host, pid);
    HANDLE stop = NULL, ready = NULL;
    if (!err) {
        WCHAR name[96];
        StringCchPrintfW(name, ARRAYSIZE(name), L"Local\\Zet.VirtualDisplay.%ls", argv[2]);
        stop = OpenEventW(SYNCHRONIZE, FALSE, name);
        if (!stop) err = GetLastError();
        else {
            StringCchPrintfW(name, ARRAYSIZE(name), L"Local\\Zet.VirtualDisplay.Ready.%ls", argv[2]);
            ready = OpenEventW(EVENT_MODIFY_STATE, FALSE, name);
            if (!ready) err = GetLastError();
        }
    }
    if (!err) {
        HANDLE wait[] = {stop, host};
        // UAC or driver staging can outlive a cancelled request.
        DWORD index = WaitForMultipleObjects(2, wait, FALSE, 0);
        if (index == WAIT_FAILED) err = GetLastError();
        else if (index == WAIT_TIMEOUT) {
            err = stage_signed_package(argv[2]);
            if (!err) {
                index = WaitForMultipleObjects(2, wait, FALSE, 0);
                if (index == WAIT_FAILED) err = GetLastError();
                else if (index == WAIT_TIMEOUT) err = own_display(host, stop, ready, &container);
            }
        }
    }
    if (ready) CloseHandle(ready);
    if (stop) CloseHandle(stop);
    CloseHandle(host);
    return err;
}

int wmain(int argc, WCHAR **argv) { return (int)run(argc, argv); }

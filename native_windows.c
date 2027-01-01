// Win32 host primitives. The Foundation package owns dispatch and policy.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <aclapi.h>
#include <fcntl.h>
#include <io.h>
#include <stdio.h>
#include <stdlib.h>
#include <wchar.h>

// Foundation 1.7.11 emits a narrow main and reads argv bytes as UTF-8.
// Win32's narrow CRT startup uses the active ANSI code page, which can
// silently alter a mission objective or path. Start with the wide CRT
// argument vector instead, preserving its parsing and quoting rules.
extern int gc_foundation_main(int argc, char **argv);

int wmain(int argc, wchar_t **wide) {
    if (argc < 1) return 2;
    char **argv = calloc((size_t)argc + 1, sizeof(*argv));
    if (!argv) return 3;
    int result = 2;
    for (int i = 0; i < argc; ++i) {
        int n = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, wide[i], -1,
                                    NULL, 0, NULL, NULL);
        if (!n) goto cleanup;
        argv[i] = malloc((size_t)n);
        if (!argv[i]) { result = 3; goto cleanup; }
        if (WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, wide[i], -1,
                                argv[i], n, NULL, NULL) != n) goto cleanup;
    }
    result = gc_foundation_main(argc, argv);
cleanup:
    for (int i = 0; i < argc; ++i) free(argv[i]);
    free(argv);
    return result;
}

int gc_platform(void) { return 3; }
int gc_linux_x64(void) { return 0; }
// Foundation's Windows process backend owns the child job and its handles.
int gc_finish_children(void) { return 1; }

int gc_protect_descriptors(void) {
    // Preserve console input/output handles. Keep redirected journal bytes
    // independent of CRT newline translation, including JSONL and diffs.
    for (int i = 0; i < 3; ++i) {
        if (_get_osfhandle(i) == -1 || _get_osfhandle(i) == -2) {
            int fd = _open("NUL", (i == 0 ? _O_RDONLY : _O_WRONLY) | _O_BINARY);
            if (fd < 0) return 0;
            if (fd != i) {
                if (_dup2(fd, i) != 0) { _close(fd); return 0; }
                _close(fd);
            }
        }
        if (_setmode(i, _O_BINARY) == -1) return 0;
    }
    return 1;
}

int gc_detach_input(void) {
    int fd = _open("NUL", _O_RDONLY | _O_BINARY | _O_NOINHERIT);
    if (fd < 0) return 0;
    if (fd != 0) {
        int rc = _dup2(fd, 0);
        _close(fd);
        if (rc != 0) return 0;
    }
    return SetStdHandle(STD_INPUT_HANDLE, (HANDLE)_get_osfhandle(0)) != 0;
}

// Hold the kernel object until process exit. Volume and directory identity
// bind aliases and case variants to the same lock, across login sessions.
int gc_lock(void) {
    HANDLE dir = CreateFileW(L".", FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    if (dir == INVALID_HANDLE_VALUE) return 0;
    BY_HANDLE_FILE_INFORMATION info;
    BOOL ok = GetFileInformationByHandle(dir, &info);
    CloseHandle(dir);
    if (!ok) return 0;
    WCHAR key[96];
    if (swprintf(key, 96, L"Global\\GoshCoder-%08lx-%08lx%08lx",
            info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow) < 0) return 0;
    HANDLE lock = CreateMutexW(NULL, FALSE, key);
    if (!lock) return 0;
    if (GetLastError() == ERROR_ALREADY_EXISTS) { CloseHandle(lock); return 0; }
    return 1;
}

// Only invoked in an empty directory just created for a new workspace.
// Replace inherited ACLs before writing any policy, source or transcript.
int gc_private_directory(void) {
    HANDLE token;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) return 0;
    union { TOKEN_USER user; BYTE bytes[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE]; } identity;
    DWORD size;
    BOOL ok = GetTokenInformation(token, TokenUser, &identity, sizeof(identity), &size);
    CloseHandle(token);
    if (!ok) return 0;
    EXPLICIT_ACCESSW entry = {0};
    entry.grfAccessPermissions = FILE_ALL_ACCESS;
    entry.grfAccessMode = SET_ACCESS;
    entry.grfInheritance = SUB_CONTAINERS_AND_OBJECTS_INHERIT;
    BuildTrusteeWithSidW(&entry.Trustee, identity.user.User.Sid);
    PACL acl = NULL;
    if (SetEntriesInAclW(1, &entry, NULL, &acl) != ERROR_SUCCESS) return 0;
    WCHAR path[] = L".";
    DWORD result = SetNamedSecurityInfoW(path, SE_FILE_OBJECT,
        DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
        NULL, NULL, acl, NULL);
    LocalFree(acl);
    return result == ERROR_SUCCESS;
}

static volatile LONG interrupted;
static BOOL WINAPI on_interrupt(DWORD event) {
    if (event != CTRL_C_EVENT && event != CTRL_BREAK_EVENT) return FALSE;
    InterlockedExchange(&interrupted, 2);
    return TRUE;
}
int gc_watch_terminal(void) { return SetConsoleCtrlHandler(on_interrupt, TRUE) != 0; }
int gc_terminal_signal(void) { return (int)InterlockedCompareExchange(&interrupted, 0, 0); }

#include <foundation/runtime_core.h>
// Validate metadata on an open, non-reparse file. Never load the key into
// Foundation strings. Only the current account can be granted access.
int gc_private_header(const fdn_string *path) {
    WCHAR name[32768];
    if (!path->length || path->length >= 32767 || memchr(path->data, 0, path->length)) return 0;
    int len = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, path->data,
                                   (int)path->length, name, 32767);
    if (!len) return 0;
    name[len] = 0;
    HANDLE token;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) return 0;
    union { TOKEN_USER user; BYTE bytes[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE]; } identity;
    DWORD size;
    BOOL ok = GetTokenInformation(token, TokenUser, &identity, sizeof(identity), &size);
    CloseHandle(token);
    if (!ok) return 0;
    HANDLE file = CreateFileW(name, READ_CONTROL | FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
                              NULL, OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT, NULL);
    if (file == INVALID_HANDLE_VALUE) return 0;
    BY_HANDLE_FILE_INFORMATION info;
    PSID owner = NULL;
    PACL acl = NULL;
    PSECURITY_DESCRIPTOR security = NULL;
    ok = GetFileInformationByHandle(file, &info) && info.nNumberOfLinks == 1 &&
        !(info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)) &&
        GetSecurityInfo(file, SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                        &owner, NULL, &acl, NULL, &security) == ERROR_SUCCESS &&
        owner && EqualSid(owner, identity.user.User.Sid) && acl && IsValidAcl(acl) && acl->AceCount;
    for (DWORD i = 0; ok && i < acl->AceCount; ++i) {
        void *raw;
        if (!GetAce(acl, i, &raw)) { ok = FALSE; break; }
        ACCESS_ALLOWED_ACE *ace = raw;
        ok = ace->Header.AceType == ACCESS_ALLOWED_ACE_TYPE &&
            !(ace->Header.AceFlags & INHERIT_ONLY_ACE) && EqualSid(&ace->SidStart, owner);
    }
    if (security) LocalFree(security);
    CloseHandle(file);
    return ok != 0;
}

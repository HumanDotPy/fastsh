#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>

/*
 * Fast Win32 single-syscall-per-directory scanner for fastsh_blood.
 * Uses FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH) to return
 * file kind, size, exact 100ns Unix mtime (s + ns), and UTF-8 name in one packed
 * buffer, eliminating per-file lstat/CreateFileW kernel roundtrips on NTFS/ReFS.
 *
 * Record layout (little-endian, packed, 24-byte header + UTF-8 name):
 *   [0]      uint8_t  kind       (0 = File, 1 = Dir, 2 = Symlink/Reparse)
 *   [1]      uint8_t  flags      (bit 0 = readonly)
 *   [2..4]   uint16_t name_len   (UTF-8 byte length)
 *   [4..12]  uint64_t file_size
 *   [12..20] int64_t  mtime_s    (Unix epoch seconds)
 *   [20..24] uint32_t mtime_ns   (nanoseconds 0..999999900)
 *   [24..]   uint8_t  name[name_len]
 *
 * Return codes:
 *   0  : success (*out_written = total bytes written)
 *  -2  : out_cap too small (*out_written = required bytes to retry)
 *  -3  : directory not found
 *  -4  : access denied
 *  -5  : path is not a directory
 *  -1  : other error
 */

static inline void filetime_to_unix(FILETIME ft, int64_t *out_s, uint32_t *out_ns) {
    uint64_t ticks = ((uint64_t)ft.dwHighDateTime << 32) | (uint64_t)ft.dwLowDateTime;
    const uint64_t EPOCH_DIFF = 116444736000000000ULL;
    if (ticks >= EPOCH_DIFF) {
        uint64_t diff = ticks - EPOCH_DIFF;
        *out_s = (int64_t)(diff / 10000000ULL);
        *out_ns = (uint32_t)((diff % 10000000ULL) * 100ULL);
    } else {
        uint64_t diff = EPOCH_DIFF - ticks;
        uint64_t sec = diff / 10000000ULL;
        uint64_t rem = diff % 10000000ULL;
        if (rem == 0) {
            *out_s = -(int64_t)sec;
            *out_ns = 0;
        } else {
            *out_s = -(int64_t)(sec + 1ULL);
            *out_ns = (uint32_t)((10000000ULL - rem) * 100ULL);
        }
    }
}

static int utf8_to_wide_path(const uint8_t *src, size_t src_len, int append_wildcard,
                             wchar_t *stack_buf, size_t stack_cap, wchar_t **out_heap, size_t *out_len) {
    *out_heap = NULL;
    if (src_len == 0 || src_len > 32000) return -1;
    int need = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)src, (int)src_len, NULL, 0);
    if (need <= 0) return -1;

    /* Reserve room for optional \\?\ prefix (4) + optional \* (2) + NUL (1) */
    size_t extra = 8;
    size_t total_cap = (size_t)need + extra;
    wchar_t *buf = stack_buf;
    if (total_cap > stack_cap) {
        buf = (wchar_t *)HeapAlloc(GetProcessHeap(), 0, total_cap * sizeof(wchar_t));
        if (!buf) return -1;
        *out_heap = buf;
    }

    int use_verbatim = 0;
    /* Add \\?\ for long drive paths (e.g. C:\...) when not already prefixed */
    if (need >= 240 && src_len >= 3 &&
        ((src[0] >= 'A' && src[0] <= 'Z') || (src[0] >= 'a' && src[0] <= 'z')) &&
        src[1] == ':' && (src[2] == '\\' || src[2] == '/')) {
        use_verbatim = 1;
    }

    size_t pos = 0;
    if (use_verbatim) {
        buf[0] = L'\\';
        buf[1] = L'\\';
        buf[2] = L'?';
        buf[3] = L'\\';
        pos = 4;
    }

    int written = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)src, (int)src_len,
                                      buf + pos, need);
    if (written <= 0) {
        if (*out_heap) { HeapFree(GetProcessHeap(), 0, *out_heap); *out_heap = NULL; }
        return -1;
    }
    size_t end = pos + (size_t)written;
    for (size_t i = pos; i < end; i++) {
        if (buf[i] == L'/') buf[i] = L'\\';
    }
    if (append_wildcard) {
        if (end > pos && buf[end - 1] != L'\\') {
            buf[end++] = L'\\';
        }
        buf[end++] = L'*';
    }
    buf[end] = L'\0';
    *out_len = end;
    return 0;
}

int32_t win_dirscan_list(
    const uint8_t *dir_ptr, size_t dir_len,
    uint8_t *out_ptr, size_t out_cap,
    uint64_t *out_written
) {
    if (!out_written) return -1;
    *out_written = 0;
    if (!dir_ptr || dir_len == 0) return -1;

    wchar_t stack_wpath[512];
    wchar_t *heap_wpath = NULL;
    size_t wlen = 0;
    if (utf8_to_wide_path(dir_ptr, dir_len, 1, stack_wpath, 512, &heap_wpath, &wlen) != 0) {
        return -1;
    }
    const wchar_t *wpat = heap_wpath ? heap_wpath : stack_wpath;

    WIN32_FIND_DATAW ffd;
    HANDLE h = FindFirstFileExW(
        wpat,
        FindExInfoBasic,
        &ffd,
        FindExSearchNameMatch,
        NULL,
        FIND_FIRST_EX_LARGE_FETCH
    );
    if (h == INVALID_HANDLE_VALUE) {
        DWORD err = GetLastError();
        if (heap_wpath) HeapFree(GetProcessHeap(), 0, heap_wpath);
        if (err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND) {
            /* Distinguish empty/missing dir vs non-directory parent */
            return -3;
        }
        if (err == ERROR_ACCESS_DENIED) return -4;
        if (err == ERROR_DIRECTORY) return -5;
        return -1;
    }

    uint64_t needed = 0;
    int overflow = 0;
    char name_utf8[1024];

    do {
        const wchar_t *fn = ffd.cFileName;
        if (fn[0] == L'.' && (fn[1] == L'\0' || (fn[1] == L'.' && fn[2] == L'\0'))) {
            continue;
        }
        int nlen = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, fn, -1, name_utf8, (int)sizeof(name_utf8), NULL, NULL);
        if (nlen <= 1 || nlen - 1 > 65535) {
            /* Unrepresentable UTF-16 surrogate or absurdly long filename -> fallback */
            FindClose(h);
            if (heap_wpath) HeapFree(GetProcessHeap(), 0, heap_wpath);
            return -1;
        }
        uint16_t ulen = (uint16_t)(nlen - 1);
        uint64_t rec_len = 24ULL + (uint64_t)ulen;

        if (!overflow && needed + rec_len <= (uint64_t)out_cap && out_ptr != NULL) {
            uint8_t *dst = out_ptr + needed;
            DWORD attr = ffd.dwFileAttributes;
            uint8_t kind = 0;
            if ((attr & FILE_ATTRIBUTE_REPARSE_POINT) != 0) {
                kind = 2;
            } else if ((attr & FILE_ATTRIBUTE_DIRECTORY) != 0) {
                kind = 1;
            }
            uint8_t flags = (attr & FILE_ATTRIBUTE_READONLY) ? 1 : 0;
            uint64_t sz = ((uint64_t)ffd.nFileSizeHigh << 32) | (uint64_t)ffd.nFileSizeLow;
            int64_t ms = 0;
            uint32_t mns = 0;
            filetime_to_unix(ffd.ftLastWriteTime, &ms, &mns);

            dst[0] = kind;
            dst[1] = flags;
            memcpy(dst + 2, &ulen, 2);
            memcpy(dst + 4, &sz, 8);
            memcpy(dst + 12, &ms, 8);
            memcpy(dst + 20, &mns, 4);
            memcpy(dst + 24, name_utf8, ulen);
        } else {
            overflow = 1;
        }
        needed += rec_len;
    } while (FindNextFileW(h, &ffd));

    DWORD last_err = GetLastError();
    FindClose(h);
    if (heap_wpath) HeapFree(GetProcessHeap(), 0, heap_wpath);

    if (last_err != ERROR_NO_MORE_FILES) {
        return -1;
    }
    *out_written = needed;
    return overflow ? -2 : 0;
}

int32_t win_dirscan_stat_one(
    const uint8_t *path_ptr, size_t path_len,
    uint8_t *out_kind,
    uint64_t *out_size,
    int64_t *out_mtime_s,
    uint32_t *out_mtime_ns
) {
    if (!path_ptr || path_len == 0 || !out_kind || !out_size || !out_mtime_s || !out_mtime_ns) {
        return -1;
    }
    wchar_t stack_wpath[512];
    wchar_t *heap_wpath = NULL;
    size_t wlen = 0;
    if (utf8_to_wide_path(path_ptr, path_len, 0, stack_wpath, 512, &heap_wpath, &wlen) != 0) {
        return -1;
    }
    const wchar_t *wp = heap_wpath ? heap_wpath : stack_wpath;
    WIN32_FILE_ATTRIBUTE_DATA fad;
    BOOL ok = GetFileAttributesExW(wp, GetFileExInfoStandard, &fad);
    DWORD err = ok ? 0 : GetLastError();
    if (heap_wpath) HeapFree(GetProcessHeap(), 0, heap_wpath);
    if (!ok) {
        if (err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND) return -3;
        if (err == ERROR_ACCESS_DENIED) return -4;
        return -1;
    }
    DWORD attr = fad.dwFileAttributes;
    if ((attr & FILE_ATTRIBUTE_REPARSE_POINT) != 0) {
        *out_kind = 2;
    } else if ((attr & FILE_ATTRIBUTE_DIRECTORY) != 0) {
        *out_kind = 1;
    } else {
        *out_kind = 0;
    }
    *out_size = ((uint64_t)fad.nFileSizeHigh << 32) | (uint64_t)fad.nFileSizeLow;
    filetime_to_unix(fad.ftLastWriteTime, out_mtime_s, out_mtime_ns);
    return 0;
}

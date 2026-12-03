#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <tapi.h>
#include <errno.h>
#include <stdio.h>
#include <wchar.h>

#define TAPI_VERSION 0x00020000u
#define BUF_SIZE 4096u

static const WCHAR provider_file[] = L"StreetblockSipTapi.tsp";
static const WCHAR provider_name[] = L"Streetblock SIP";
static HANDLE stop_event;

static int report_error(const char *action, LONG result)
{
    fprintf(stderr, "%s failed (0x%08lX)\n", action, (unsigned long)(DWORD)result);
    return 1;
}

static BOOL WINAPI on_console_event(DWORD event)
{
    if (event != CTRL_C_EVENT && event != CTRL_BREAK_EVENT)
        return FALSE;
    SetEvent(stop_event);
    return TRUE;
}

static const WCHAR *read_text(const void *buffer, DWORD size, DWORD offset, DWORD length)
{
    if (offset > size || length > size - offset || offset % sizeof(WCHAR) ||
        length < sizeof(WCHAR) || length % sizeof(WCHAR))
        return L"";

    const WCHAR *text = (const WCHAR *)((const char *)buffer + offset);
    return text[length / sizeof(WCHAR) - 1] ? L"" : text;
}

static LONG find_line(HLINEAPP app, DWORD count, DWORD *selected)
{
    for (DWORD id = 0; id < count; ++id) {
        LINEEXTENSIONID extension;
        DWORD negotiated = 0;
        if (lineNegotiateAPIVersion(app, id, TAPI_VERSION, TAPI_VERSION, &negotiated, &extension))
            continue;

        union { LINEDEVCAPS caps; BYTE bytes[BUF_SIZE]; } buffer = {0};
        buffer.caps.dwTotalSize = sizeof(buffer);
        if (lineGetDevCapsW(app, id, negotiated, 0, &buffer.caps))
            continue;

        const WCHAR *name = read_text(&buffer, sizeof(buffer), buffer.caps.dwLineNameOffset,
                                      buffer.caps.dwLineNameSize);
        if (wcscmp(name, provider_name) == 0) {
            *selected = id;
            return 0;
        }
    }
    return (LONG)LINEERR_NODEVICE;
}

static void print_caller(HCALL call)
{
    union { LINECALLINFO info; BYTE bytes[BUF_SIZE]; } buffer = {0};
    buffer.info.dwTotalSize = sizeof(buffer);
    LONG result = lineGetCallInfoW(call, &buffer.info);
    if (result) {
        report_error("lineGetCallInfoW", result);
        return;
    }
    const WCHAR *number = read_text(&buffer, sizeof(buffer), buffer.info.dwCallerIDOffset,
                                    buffer.info.dwCallerIDSize);
    if (!*number)
        number = L"(unavailable)";
    wprintf(L"Caller %ls\n", number);
}

static const char *call_state(DWORD_PTR state)
{
    switch (state) {
    case LINECALLSTATE_OFFERING: return "OFFERING";
    case LINECALLSTATE_DIALING: return "DIALING";
    case LINECALLSTATE_RINGBACK: return "RINGBACK";
    case LINECALLSTATE_CONNECTED: return "CONNECTED";
    case LINECALLSTATE_DISCONNECTED: return "DISCONNECTED";
    case LINECALLSTATE_IDLE: return "IDLE";
    default: return "OTHER";
    }
}

static int watch_messages(HLINEAPP app, HANDLE notification, HCALL outgoing, LONG request)
{
    HANDLE handles[] = {stop_event, notification};
    ULONGLONG deadline = GetTickCount64() + 120000;
    while (TRUE) {
        DWORD wait = WaitForMultipleObjects(ARRAYSIZE(handles), handles, FALSE, 500);
        if (wait == WAIT_OBJECT_0)
            return 0;
        if (wait == WAIT_FAILED)
            return report_error("WaitForMultipleObjects", (LONG)GetLastError());
        if (outgoing && GetTickCount64() >= deadline) {
            fprintf(stderr, "Timed out waiting for the outgoing test call to end\n");
            return 1;
        }
        if (wait != WAIT_OBJECT_0 + 1)
            continue;

        LINEMESSAGE message;
        while (lineGetMessage(app, &message, 0) == 0) {
            if (message.dwMessageID == LINE_REPLY) {
                wprintf(L"LINE_REPLY request %lu, result 0x%08lX\n",
                        (unsigned long)message.dwParam1, (unsigned long)(DWORD)message.dwParam2);
                if (request > 0 && message.dwParam1 == (DWORD_PTR)request && message.dwParam2)
                    return report_error("lineMakeCallW (completion)", (LONG)message.dwParam2);
            } else if (message.dwMessageID == LINE_CALLSTATE) {
                HCALL call = (HCALL)message.hDevice;
                wprintf(L"LINE_CALLSTATE %hs\n", call_state(message.dwParam1));
                if (message.dwParam1 == LINECALLSTATE_OFFERING)
                    print_caller(call);
                if (message.dwParam1 == LINECALLSTATE_IDLE) {
                    lineDeallocateCall(call);
                    if (call == outgoing)
                        return 0;
                }
            } else if (message.dwMessageID == LINE_LINEDEVSTATE) {
                wprintf(L"LINE_LINEDEVSTATE 0x%08lX\n", (unsigned long)(DWORD)message.dwParam1);
            }
            fflush(stdout);
        }
    }
}

static int use_line(const WCHAR *number, BOOL list_only)
{
    HLINEAPP app = 0;
    DWORD devices = 0;
    DWORD api = TAPI_VERSION;
    LINEINITIALIZEEXPARAMS params = {0};
    params.dwTotalSize = sizeof(params);
    params.dwOptions = LINEINITIALIZEEXOPTION_USEEVENT;

    LONG result = lineInitializeExW(&app, GetModuleHandleW(NULL), NULL, L"Streetblock TAPI probe",
                                    &devices, &api, &params);
    if (result)
        return report_error("lineInitializeExW", result);

    DWORD target = 0;
    HLINE line = 0;
    int status = 0;
    result = find_line(app, devices, &target);
    if (result) {
        status = report_error("find Streetblock SIP line", result);
    } else {
        wprintf(L"Streetblock SIP, TAPI device %lu\n", (unsigned long)target);
        if (!list_only) {
            result = lineOpenW(app, target, &line, TAPI_VERSION, 0, 0, LINECALLPRIVILEGE_OWNER,
                               LINEMEDIAMODE_INTERACTIVEVOICE, NULL);
            if (result)
                status = report_error("lineOpenW", result);
        }
    }

    if (line) {
        lineSetStatusMessages(line, LINEDEVSTATE_CONNECTED | LINEDEVSTATE_DISCONNECTED |
                                   LINEDEVSTATE_INSERVICE | LINEDEVSTATE_OUTOFSERVICE, 0);
        LINEDEVSTATUS line_status = {0};
        line_status.dwTotalSize = sizeof(line_status);
        result = lineGetLineDevStatus(line, &line_status);
        if (result) {
            report_error("lineGetLineDevStatus", result);
        } else {
            wprintf(L"IPC %ls\n", (line_status.dwDevStatusFlags & LINEDEVSTATUSFLAGS_CONNECTED) ?
                                    L"connected" : L"offline");
        }

        stop_event = CreateEventW(NULL, TRUE, FALSE, NULL);
        if (!stop_event) {
            status = report_error("CreateEventW", (LONG)GetLastError());
        } else {
            HCALL outgoing = 0;
            SetConsoleCtrlHandler(on_console_event, TRUE);
            result = number ? lineMakeCallW(line, &outgoing, number, 0, NULL) : 0;
            if (result < 0)
                status = report_error("lineMakeCallW", result);
            else
                status = watch_messages(app, params.Handles.hEvent, outgoing, result);
            SetConsoleCtrlHandler(on_console_event, FALSE);
            CloseHandle(stop_event);
        }
        lineClose(line);
    }
    lineShutdown(app);
    return status;
}

static int install_provider(void)
{
    WCHAR path[MAX_PATH];
    UINT length = GetSystemDirectoryW(path, ARRAYSIZE(path));
    if (!length || length + ARRAYSIZE(provider_file) + 1 > ARRAYSIZE(path))
        return report_error("GetSystemDirectoryW", (LONG)GetLastError());
    path[length++] = L'\\';
    memcpy(path + length, provider_file, sizeof(provider_file));
    if (GetFileAttributesW(path) == INVALID_FILE_ATTRIBUTES)
        return report_error("Find provider in System32", (LONG)GetLastError());

    DWORD id = 0;
    LONG result = lineAddProviderW(path, NULL, &id);
    if (result)
        return report_error("lineAddProviderW", result);
    wprintf(L"Installed provider ID %lu\n", (unsigned long)id);
    return 0;
}

static int uninstall_provider(const WCHAR *argument)
{
    WCHAR *end = NULL;
    errno = 0;
    unsigned long id = wcstoul(argument, &end, 10);
    if (argument[0] < L'0' || argument[0] > L'9' || *end || id == 0 || errno == ERANGE) {
        fprintf(stderr, "Use the provider ID printed by install\n");
        return 2;
    }

    union { LINEPROVIDERLIST list; BYTE bytes[BUF_SIZE]; } buffer = {0};
    buffer.list.dwTotalSize = sizeof(buffer);
    LONG result = lineGetProviderListW(TAPI_VERSION, &buffer.list);
    if (result)
        return report_error("lineGetProviderListW", result);
    DWORD offset = buffer.list.dwProviderListOffset;
    if (offset > sizeof(buffer) || offset % sizeof(DWORD) ||
        buffer.list.dwNumProviders > (sizeof(buffer) - offset) / sizeof(LINEPROVIDERENTRY))
        return report_error("Read TAPI provider list", (LONG)LINEERR_OPERATIONFAILED);

    const LINEPROVIDERENTRY *entries = (const LINEPROVIDERENTRY *)(buffer.bytes + offset);
    for (DWORD i = 0; i < buffer.list.dwNumProviders; ++i) {
        const LINEPROVIDERENTRY *entry = &entries[i];
        if (entry->dwPermanentProviderID != id)
            continue;

        const WCHAR *path = read_text(&buffer, sizeof(buffer), entry->dwProviderFilenameOffset,
                                      entry->dwProviderFilenameSize);
        const WCHAR *base = wcsrchr(path, L'\\');
        if (_wcsicmp(base ? base + 1 : path, provider_file) == 0) {
            result = lineRemoveProvider((DWORD)id, NULL);
            return result ? report_error("lineRemoveProvider", result) : 0;
        }
    }

    fprintf(stderr, "The specified ID does not match the Streetblock provider\n");
    return 2;
}

int wmain(int argc, WCHAR **argv)
{
    if (argc == 2 && wcscmp(argv[1], L"install") == 0)
        return install_provider();
    if (argc == 3 && wcscmp(argv[1], L"uninstall") == 0)
        return uninstall_provider(argv[2]);
    if (argc == 2 && wcscmp(argv[1], L"list") == 0)
        return use_line(NULL, TRUE);
    if (argc == 2 && wcscmp(argv[1], L"watch") == 0)
        return use_line(NULL, FALSE);
    if (argc == 3 && wcscmp(argv[1], L"dial") == 0)
        return use_line(argv[2], FALSE);

    fprintf(stderr, "Usage: tapi-probe install | uninstall ID | list | watch | dial NUMBER\n");
    return 2;
}

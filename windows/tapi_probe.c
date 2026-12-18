#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <tapi.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <wchar.h>

#define TAPI_VERSION 0x00020000u
#define BUF_SIZE 4096u

static const WCHAR provider_file[] = L"StreetblockSipTapi.tsp";
static const WCHAR provider_name[] = L"Streetblock SIP";
static HANDLE stop_event;

typedef enum { LIST, WATCH, DIAL, HOLD, SWAP, BLIND, CONSULT, CONFERENCE, MERGE } Mode;

typedef struct {
    HLINEAPP app;
    HANDLE notification;
    Mode mode;
    /* TAPI can write the handles only when it delivers LINE_REPLY. Keep
     * these buffers alive until lineShutdown, including on cancellation. */
    /* Individual parties first, then the local conference parent. */
    HCALL calls[3];
    DWORD states[3];
} Probe;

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
    case LINECALLSTATE_DIALTONE: return "DIALTONE";
    case LINECALLSTATE_DIALING: return "DIALING";
    case LINECALLSTATE_RINGBACK: return "RINGBACK";
    case LINECALLSTATE_BUSY: return "BUSY";
    case LINECALLSTATE_PROCEEDING: return "PROCEEDING";
    case LINECALLSTATE_CONNECTED: return "CONNECTED";
    case LINECALLSTATE_ONHOLD: return "ONHOLD";
    case LINECALLSTATE_CONFERENCED: return "CONFERENCED";
    case LINECALLSTATE_ONHOLDPENDCONF: return "ONHOLDPENDCONF";
    case LINECALLSTATE_ONHOLDPENDTRANSFER: return "ONHOLDPENDTRANSFER";
    case LINECALLSTATE_DISCONNECTED: return "DISCONNECTED";
    case LINECALLSTATE_IDLE: return "IDLE";
    default: return "OTHER";
    }
}

/* Only one operation is outstanding. A successful LINE_REPLY acknowledges it,
 * but the next operation also needs the right state on each affected call. */
static int wait_states(Probe *probe, const char *action, LONG request, DWORD first,
                       DWORD second, DWORD parent)
{
    if (request < 0)
        return report_error(action, request);
    if (action) {
        wprintf(L"%hs request %ld\n", action, request);
        fflush(stdout);
    }

    HANDLE handles[] = {stop_event, probe->notification};
    const DWORD expected[] = {first, second, parent};
    ULONGLONG deadline = GetTickCount64() + 120000;
    while (TRUE) {
        DWORD wait = WaitForMultipleObjects(ARRAYSIZE(handles), handles, FALSE, 500);
        if (wait == WAIT_OBJECT_0)
            return probe->mode == WATCH || probe->mode == DIAL ? 0 : 1;
        if (wait == WAIT_FAILED)
            return report_error("WaitForMultipleObjects", (LONG)GetLastError());
        if (action && GetTickCount64() >= deadline) {
            fprintf(stderr, "%s timed out (pending request %ld, first %s, second %s, parent %s)\n",
                    action, request, call_state(probe->states[0]), call_state(probe->states[1]),
                    call_state(probe->states[2]));
            return 1;
        }
        if (wait != WAIT_OBJECT_0 + 1)
            continue;

        LINEMESSAGE message;
        while (lineGetMessage(probe->app, &message, 0) == 0) {
            if (message.dwMessageID == LINE_REPLY) {
                wprintf(L"LINE_REPLY request %lu, result 0x%08lX\n",
                        (unsigned long)message.dwParam1, (unsigned long)(DWORD)message.dwParam2);
                if (request > 0 && message.dwParam1 == (DWORD_PTR)request) {
                    if (message.dwParam2)
                        return report_error(action, (LONG)message.dwParam2);
                    request = 0;
                }
            } else if (message.dwMessageID == LINE_CALLSTATE) {
                HCALL call = (HCALL)message.hDevice;
                wprintf(L"LINE_CALLSTATE %hs (call %lu)\n",
                        call_state(message.dwParam1), (unsigned long)call);
                if (message.dwParam1 == LINECALLSTATE_OFFERING)
                    print_caller(call);
                BOOL known = FALSE;
                for (size_t i = 0; i < ARRAYSIZE(probe->calls); ++i) {
                    if (call && call == probe->calls[i]) {
                        probe->states[i] = (DWORD)message.dwParam1;
                        known = TRUE;
                        break;
                    }
                }
                if (!known && message.dwParam1 == LINECALLSTATE_IDLE)
                    lineDeallocateCall(call);
            } else if (message.dwMessageID == LINE_LINEDEVSTATE) {
                wprintf(L"LINE_LINEDEVSTATE 0x%08lX\n", (unsigned long)(DWORD)message.dwParam1);
            } else if (message.dwMessageID == LINE_CLOSE) {
                return report_error("Line closed", (LONG)LINEERR_INVALLINEHANDLE);
            }
            fflush(stdout);
        }
        if (!action || request)
            continue;
        BOOL ready = TRUE;
        for (size_t i = 0; i < ARRAYSIZE(expected); ++i) {
            if (!expected[i] || (probe->states[i] & expected[i]))
                continue;
            if (expected[i] != LINECALLSTATE_IDLE &&
                (probe->states[i] & (LINECALLSTATE_BUSY | LINECALLSTATE_SPECIALINFO |
                                     LINECALLSTATE_DISCONNECTED | LINECALLSTATE_IDLE))) {
                fprintf(stderr, "%s failed: call %lu reached %s\n", action,
                        (unsigned long)probe->calls[i], call_state(probe->states[i]));
                return 1;
            }
            ready = FALSE;
        }
        if (ready)
            return 0;
    }
}

static int wait_step(Probe *probe, const char *action, LONG request, DWORD first, DWORD second)
{
    return wait_states(probe, action, request, first, second, 0);
}

/* Check what TAPI itself associates with the parent, as a CRM would. */
static int verify_conference(const HCALL *calls)
{
    union { LINECALLLIST list; BYTE bytes[BUF_SIZE]; } buffer = {0};
    buffer.list.dwTotalSize = sizeof(buffer);
    LONG result = lineGetConfRelatedCalls(calls[2], &buffer.list);
    if (result)
        return report_error("lineGetConfRelatedCalls", result);
    HCALL members[3];
    DWORD offset = buffer.list.dwCallsOffset;
    DWORD used = buffer.list.dwUsedSize;
    if (used > sizeof(buffer) || offset < sizeof(LINECALLLIST) || offset > used ||
        buffer.list.dwCallsNumEntries != ARRAYSIZE(members) ||
        buffer.list.dwCallsSize != sizeof(members) || sizeof(members) > used - offset)
        return report_error("Expected a parent and two members", (LONG)LINEERR_OPERATIONFAILED);
    memcpy(members, buffer.bytes + offset, sizeof(members));
    if (members[0] != calls[2] ||
        !((members[1] == calls[0] && members[2] == calls[1]) ||
          (members[1] == calls[1] && members[2] == calls[0])))
        return report_error("Unexpected conference membership", (LONG)LINEERR_OPERATIONFAILED);
    return 0;
}

static int exercise_conference(Probe *probe, HLINE line, const WCHAR *target)
{
    HCALL *calls = probe->calls;
    const DWORD member = LINECALLSTATE_CONFERENCED;
    const DWORD pending = LINECALLSTATE_ONHOLDPENDCONF;
    LONG request;
    if (probe->mode == CONFERENCE) {
        request = lineSetupConferenceW(calls[0], line, &calls[2], &calls[1], 3, NULL);
        if (wait_states(probe, "lineSetupConferenceW", request, member,
                        LINECALLSTATE_DIALTONE, pending))
            return 1;
        request = lineDialW(calls[1], target, 0);
        if (wait_states(probe, "lineDialW", request, member, LINECALLSTATE_CONNECTED, pending))
            return 1;
        request = lineAddToConference(calls[2], calls[1]);
    } else {
        if (wait_step(probe, "lineHold", lineHold(calls[0]), LINECALLSTATE_ONHOLD, 0))
            return 1;
        request = lineMakeCallW(line, &calls[1], target, 0, NULL);
        if (wait_step(probe, "lineMakeCallW (second)", request, LINECALLSTATE_ONHOLD,
                      LINECALLSTATE_CONNECTED))
            return 1;
        request = lineCompleteTransfer(calls[0], calls[1], &calls[2], LINETRANSFERMODE_CONFERENCE);
    }
    const char *action = probe->mode == CONFERENCE ? "lineAddToConference" : "lineCompleteTransfer";
    if (wait_states(probe, action, request, member, member, LINECALLSTATE_CONNECTED) ||
        verify_conference(calls))
        return 1;
    wprintf(L"Three-way call active. Check audio in all three directions for 10 seconds.\n");
    fflush(stdout);
    if (WaitForSingleObject(stop_event, 10000) != WAIT_TIMEOUT || verify_conference(calls))
        return 1;
    if (probe->mode == MERGE) {
        request = lineDrop(calls[2], NULL, 0);
        return wait_states(probe, "lineDrop (conference)", request, LINECALLSTATE_IDLE,
                           LINECALLSTATE_IDLE, LINECALLSTATE_IDLE);
    }
    request = lineRemoveFromConference(calls[1]);
    if (wait_states(probe, "lineRemoveFromConference", request, LINECALLSTATE_CONNECTED,
                    LINECALLSTATE_ONHOLD, LINECALLSTATE_IDLE))
        return 1;
    if (wait_step(probe, "lineDrop (held)", lineDrop(calls[1], NULL, 0),
                  LINECALLSTATE_CONNECTED, LINECALLSTATE_IDLE))
        return 1;
    return wait_step(probe, "lineDrop", lineDrop(calls[0], NULL, 0), LINECALLSTATE_IDLE, 0);
}

static int exercise(Probe *probe, HLINE line, const WCHAR *number, const WCHAR *target)
{
    HCALL *calls = probe->calls;
    if (probe->mode == WATCH)
        return wait_step(probe, NULL, 0, 0, 0);

    LONG request = lineMakeCallW(line, &calls[0], number, 0, NULL);
    if (probe->mode == DIAL)
        return wait_step(probe, "lineMakeCallW", request, LINECALLSTATE_IDLE, 0);
    if (wait_step(probe, "lineMakeCallW", request, LINECALLSTATE_CONNECTED, 0))
        return 1;

    if (probe->mode == CONFERENCE || probe->mode == MERGE)
        return exercise_conference(probe, line, target);
    if (probe->mode == BLIND)
        return wait_step(probe, "lineBlindTransferW", lineBlindTransferW(calls[0], target, 0),
                         LINECALLSTATE_IDLE, 0);
    if (probe->mode == CONSULT) {
        DWORD parked = LINECALLSTATE_ONHOLDPENDTRANSFER | LINECALLSTATE_ONHOLD;
        request = lineSetupTransferW(calls[0], &calls[1], NULL);
        if (wait_step(probe, "lineSetupTransferW", request, parked, LINECALLSTATE_DIALTONE))
            return 1;
        if (wait_step(probe, "lineDialW", lineDialW(calls[1], target, 0),
                      parked, LINECALLSTATE_CONNECTED))
            return 1;
        request = lineCompleteTransfer(calls[0], calls[1], NULL, LINETRANSFERMODE_TRANSFER);
        return wait_step(probe, "lineCompleteTransfer", request, LINECALLSTATE_IDLE, LINECALLSTATE_IDLE);
    }

    if (wait_step(probe, "lineHold", lineHold(calls[0]), LINECALLSTATE_ONHOLD, 0))
        return 1;
    if (probe->mode == HOLD) {
        if (wait_step(probe, "lineUnhold", lineUnhold(calls[0]), LINECALLSTATE_CONNECTED, 0))
            return 1;
    } else {
        request = lineMakeCallW(line, &calls[1], target, 0, NULL);
        if (wait_step(probe, "lineMakeCallW (second)", request, LINECALLSTATE_ONHOLD,
                      LINECALLSTATE_CONNECTED))
            return 1;
        if (wait_step(probe, "lineSwapHold", lineSwapHold(calls[1], calls[0]),
                      LINECALLSTATE_CONNECTED, LINECALLSTATE_ONHOLD))
            return 1;
        if (wait_step(probe, "lineDrop (held)", lineDrop(calls[1], NULL, 0),
                      LINECALLSTATE_CONNECTED, LINECALLSTATE_IDLE))
            return 1;
    }
    return wait_step(probe, "lineDrop", lineDrop(calls[0], NULL, 0), LINECALLSTATE_IDLE, 0);
}

/* Catch an invalid transfer or swap destination before dialing the first
 * party. The provider also accepts separators in formatted phone numbers. */
static BOOL valid_destination(const WCHAR *number)
{
    unsigned int digits = 0;
    BOOL plus = FALSE;
    for (size_t i = 0; i < 256; ++i) {
        WCHAR c = number[i];
        if (!c)
            return digits >= 3 && digits <= 20;
        if (c >= L'0' && c <= L'9')
            ++digits;
        else if (c == L'+' && !plus && !digits)
            plus = TRUE;
        else if (!wcschr(L" -().", c))
            return FALSE;
    }
    return FALSE;
}

static int use_line(Mode mode, const WCHAR *number, const WCHAR *destination)
{
    if (destination && !valid_destination(destination)) {
        fprintf(stderr, "Use a second test number with 3 to 20 digits and an optional leading +\n");
        return 2;
    }
    HLINEAPP app = 0;
    Probe probe = {0};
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
        if (mode != LIST) {
            result = lineOpenW(app, target, &line, TAPI_VERSION, 0, 0, LINECALLPRIVILEGE_OWNER,
                               LINEMEDIAMODE_INTERACTIVEVOICE, NULL);
            if (result)
                status = report_error("lineOpenW", result);
        }
    }

    if (line) {
        lineSetStatusMessages(line, LINEDEVSTATE_CONNECTED | LINEDEVSTATE_DISCONNECTED |
                                   LINEDEVSTATE_INSERVICE | LINEDEVSTATE_OUTOFSERVICE, 0);
        stop_event = CreateEventW(NULL, TRUE, FALSE, NULL);
        if (!stop_event) {
            status = report_error("CreateEventW", (LONG)GetLastError());
        } else {
            probe.app = app;
            probe.notification = params.Handles.hEvent;
            probe.mode = mode;
            SetConsoleCtrlHandler(on_console_event, TRUE);
            /* The provider opens its pipe on a worker thread. Give a newly
             * initialized line time to connect, without retrying a dial. */
            LINEDEVSTATUS line_status = {0};
            line_status.dwTotalSize = sizeof(line_status);
            ULONGLONG deadline = GetTickCount64() + 5000;
            BOOL connected;
            do {
                result = lineGetLineDevStatus(line, &line_status);
                connected = (line_status.dwDevStatusFlags & LINEDEVSTATUSFLAGS_CONNECTED) != 0;
            } while (!result && !connected && mode != WATCH && GetTickCount64() < deadline &&
                     WaitForSingleObject(stop_event, 100) == WAIT_TIMEOUT);
            wprintf(L"IPC %ls\n", connected ? L"connected" : L"offline");
            if (result) {
                status = report_error("lineGetLineDevStatus", result);
            } else if (mode != WATCH && !connected) {
                fprintf(stderr, "Streetblock SIP is offline. Start the background client first.\n");
                status = 1;
            } else if (mode != WATCH && mode != DIAL &&
                       (line_status.dwNumActiveCalls || line_status.dwNumOnHoldCalls ||
                        line_status.dwNumOnHoldPendCalls)) {
                fprintf(stderr, "The exercise requires an idle Streetblock SIP line\n");
                status = 1;
            } else {
                status = exercise(&probe, line, number, destination);
            }
            for (size_t i = 0; i < ARRAYSIZE(probe.calls); ++i) {
                if (probe.states[i] == LINECALLSTATE_IDLE)
                    lineDeallocateCall(probe.calls[i]);
                else if (probe.states[i] && probe.states[i] != LINECALLSTATE_DISCONNECTED)
                    lineDrop(probe.calls[i], NULL, 0);
            }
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
        return use_line(LIST, NULL, NULL);
    if (argc == 2 && wcscmp(argv[1], L"watch") == 0)
        return use_line(WATCH, NULL, NULL);
    if (argc == 3 && wcscmp(argv[1], L"dial") == 0)
        return use_line(DIAL, argv[2], NULL);
    if (argc == 3 && wcscmp(argv[1], L"hold") == 0)
        return use_line(HOLD, argv[2], NULL);
    if (argc == 4 && wcscmp(argv[1], L"swap") == 0)
        return use_line(SWAP, argv[2], argv[3]);
    if (argc == 4 && wcscmp(argv[1], L"blind") == 0)
        return use_line(BLIND, argv[2], argv[3]);
    if (argc == 4 && wcscmp(argv[1], L"conference") == 0)
        return use_line(CONFERENCE, argv[2], argv[3]);
    if (argc == 4 && wcscmp(argv[1], L"merge") == 0)
        return use_line(MERGE, argv[2], argv[3]);
    if (argc == 4 && wcscmp(argv[1], L"consult") == 0)
        return use_line(CONSULT, argv[2], argv[3]);

    fprintf(stderr, "Usage: tapi-probe install | uninstall ID | list | watch | dial NUMBER\n"
                    "       tapi-probe hold NUMBER | swap FIRST SECOND\n"
                    "       tapi-probe blind FIRST TARGET | consult FIRST TARGET\n"
                    "       tapi-probe conference FIRST SECOND | merge FIRST SECOND\n"
                    "These exercises place real calls and may merge or transfer them automatically.\n"
                    "Use test numbers only.\n");
    return 2;
}

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <tapi.h>
#include <tspi.h>

#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <wchar.h>

#if !defined(_M_X64) && !defined(__x86_64__)
#error Windows x64 is required
#endif

#define EXPORT __declspec(dllexport) LONG WINAPI
#define TSPI_VERSION 0x00020000u
#define MAX_FRAME 256u
#define CALL_SLOTS 16u
#define INBOUND_BIT UINT32_C(0x80000000)
#define CALL_STATES (LINECALLSTATE_IDLE | LINECALLSTATE_OFFERING | LINECALLSTATE_DIALING | \
                     LINECALLSTATE_RINGBACK | LINECALLSTATE_CONNECTED | LINECALLSTATE_DISCONNECTED)
#define LINE_STATES (LINEDEVSTATE_CONNECTED | LINEDEVSTATE_DISCONNECTED | LINEDEVSTATE_INSERVICE | \
                     LINEDEVSTATE_OUTOFSERVICE | LINEDEVSTATE_NUMCALLS)

static const WCHAR pipe_name[] = L"\\\\.\\pipe\\Streetblock.SipTapi.v1";
static const WCHAR provider_name[] = L"Streetblock SIP TAPI";
static const WCHAR line_name[] = L"Streetblock SIP";
static const WCHAR line_class[] = L"tapi/line";

typedef struct {
    HDRVCALL handle;
    HTAPICALL tapi_handle;
    uint32_t wire_id;
    DWORD state;
    DWORD disconnect_mode;
    DWORD app_specific;
    SYSTEMTIME entered;
    BOOL action_pending;
    char number[MAX_FRAME];
} Call;

typedef struct {
    HANDLE stop;
    HANDLE worker;
    HANDLE pipe;
    DWORD device_id;
    DWORD permanent_id;
    HDRVLINE line;
    HTAPILINE tapi_line;
    LINEEVENT event;
    ASYNC_COMPLETION completion;
    DWORD line_events;
    DWORD address_events;
    Call calls[CALL_SLOTS];
    uint32_t next_wire_id;
    UINT_PTR next_handle;
    char frame[MAX_FRAME];
    size_t frame_used;
} Provider;

static Provider provider = { .pipe = INVALID_HANDLE_VALUE };
static INIT_ONCE lock_once = INIT_ONCE_STATIC_INIT;
static CRITICAL_SECTION mutex;

static BOOL CALLBACK initialize_lock(PINIT_ONCE once, PVOID parameter, PVOID *context)
{
    (void)once;
    (void)parameter;
    (void)context;
    InitializeCriticalSection(&mutex);
    return TRUE;
}

static void lock_provider(void)
{
    InitOnceExecuteOnce(&lock_once, initialize_lock, NULL, NULL);
    EnterCriticalSection(&mutex);
}

static void unlock_provider(void)
{
    LeaveCriticalSection(&mutex);
}

static UINT_PTR new_handle(void)
{
    if (++provider.next_handle == 0)
        ++provider.next_handle;
    return provider.next_handle;
}

static Call *find_call(HDRVCALL handle)
{
    for (size_t i = 0; handle && i < CALL_SLOTS; ++i) {
        if (provider.calls[i].handle == handle)
            return &provider.calls[i];
    }
    return NULL;
}

static Call *find_wire_id(uint32_t wire_id)
{
    for (size_t i = 0; i < CALL_SLOTS; ++i) {
        Call *call = &provider.calls[i];
        if (call->handle && call->wire_id == wire_id && call->state != LINECALLSTATE_IDLE)
            return call;
    }
    return NULL;
}

static DWORD active_calls(void)
{
    for (size_t i = 0; i < CALL_SLOTS; ++i) {
        Call *call = &provider.calls[i];
        if (call->handle && call->state != LINECALLSTATE_IDLE &&
            call->state != LINECALLSTATE_DISCONNECTED)
            return 1;
    }
    return 0;
}

static Call *new_call(uint32_t wire_id, const char *number)
{
    for (size_t i = 0; i < CALL_SLOTS; ++i) {
        Call *call = &provider.calls[i];
        if (!call->handle) {
            call->handle = (HDRVCALL)new_handle();
            call->wire_id = wire_id;
            memcpy(call->number, number, strlen(number) + 1);
            return call;
        }
    }
    return NULL;
}

/* The recursive lock orders completion, line callbacks, and handle retirement.
 * Callbacks can query this provider on the calling thread. Never wait for the
 * worker while holding the lock. */
static void notify_line(DWORD message, DWORD_PTR first, DWORD_PTR second)
{
    if (provider.event && provider.line)
        provider.event(provider.tapi_line, NULL, message, first, second, 0);
}

static void notify_line_state(DWORD states)
{
    states &= provider.line_events;
    if (states)
        notify_line(LINE_LINEDEVSTATE, states, 0);
}

static void notify_call_count(void)
{
    notify_line_state(LINEDEVSTATE_NUMCALLS);
    if (provider.address_events & LINEADDRESSSTATE_NUMCALLS)
        notify_line(LINE_ADDRESSSTATE, 0, LINEADDRESSSTATE_NUMCALLS);
}

static void notify_call_state(const Call *call)
{
    if (provider.event && call->tapi_handle) {
        DWORD mode = call->state == LINECALLSTATE_DISCONNECTED ? call->disconnect_mode : 0;
        provider.event(provider.tapi_line, call->tapi_handle, LINE_CALLSTATE, call->state, mode,
                       LINEMEDIAMODE_INTERACTIVEVOICE);
    }
}

static void set_call_state(Call *call, DWORD state)
{
    call->state = state;
    call->action_pending = FALSE;
    GetSystemTime(&call->entered);
}

static void change_call_state(Call *call, DWORD state)
{
    if (call->state != state) {
        set_call_state(call, state);
        notify_call_state(call);
    }
}

static void disconnect_call(Call *call, DWORD mode)
{
    HDRVCALL handle = call->handle;
    call->disconnect_mode = mode;
    change_call_state(call, LINECALLSTATE_DISCONNECTED);
    call = find_call(handle);
    if (call) {
        if (call->tapi_handle)
            change_call_state(call, LINECALLSTATE_IDLE);
        else
            ZeroMemory(call, sizeof(*call));
    }
    notify_call_count();
}

static BOOL pipe_connected(void)
{
    return provider.pipe != INVALID_HANDLE_VALUE;
}

static void close_pipe(void)
{
    if (!pipe_connected())
        return;

    CloseHandle(provider.pipe);
    provider.pipe = INVALID_HANDLE_VALUE;
    provider.frame_used = 0;
    for (size_t i = 0; i < CALL_SLOTS; ++i) {
        Call *call = &provider.calls[i];
        if (call->handle && call->state != LINECALLSTATE_IDLE)
            disconnect_call(call, LINEDISCONNECTMODE_UNAVAIL);
    }
    notify_line_state(LINEDEVSTATE_DISCONNECTED | LINEDEVSTATE_OUTOFSERVICE);
}

static BOOL send_command(const char *command, uint32_t id, const char *number)
{
    char buffer[MAX_FRAME];
    int length;

    if (!pipe_connected())
        return FALSE;
    if (number)
        length = snprintf(buffer, sizeof(buffer), "%s\t%lu\t%s\n", command,
                          (unsigned long)id, number);
    else
        length = snprintf(buffer, sizeof(buffer), "%s\t%lu\n", command, (unsigned long)id);
    if (length <= 0 || (size_t)length >= sizeof(buffer))
        return FALSE;

    DWORD written = 0;
    if (!WriteFile(provider.pipe, buffer, (DWORD)length, &written, NULL) ||
        written != (DWORD)length) {
        close_pipe();
        return FALSE;
    }
    return TRUE;
}

static BOOL parse_id(const char *text, uint32_t *id)
{
    uint32_t value = 0;
    for (; *text; ++text) {
        if (*text < '0' || *text > '9')
            return FALSE;
        uint32_t digit = (uint32_t)(*text - '0');
        if (value > (UINT32_MAX - digit) / 10u)
            return FALSE;
        value = value * 10u + digit;
    }
    *id = value;
    return value != 0;
}

static BOOL valid_number(const char *number)
{
    const char *digits = number + (number[0] == '+');
    size_t length = strlen(digits);
    if (length == 0 || length > 32 || (number[0] == '+' && (length > 15 || digits[0] == '0')))
        return FALSE;

    for (; *digits; ++digits) {
        if (*digits < '0' || *digits > '9')
            return FALSE;
    }
    return TRUE;
}

static BOOL normalize_number(LPCWSTR address, char number[MAX_FRAME])
{
    if (!address)
        return FALSE;

    size_t used = 0;
    for (size_t i = 0; i < MAX_FRAME; ++i) {
        WCHAR character = address[i];
        if (character == L'\0') {
            number[used] = '\0';
            return valid_number(number);
        }
        if (character == L' ' || character == L'-' ||
            character == L'(' || character == L')' || character == L'.')
            continue;
        if ((character < L'0' || character > L'9') && character != L'+')
            return FALSE;
        if (used == MAX_FRAME - 1)
            return FALSE;
        number[used++] = (char)character;
    }
    return FALSE;
}

static DWORD decode_state(const char *text)
{
    if (strcmp(text, "OFFERING") == 0)
        return LINECALLSTATE_OFFERING;
    if (strcmp(text, "DIALING") == 0)
        return LINECALLSTATE_DIALING;
    if (strcmp(text, "RINGBACK") == 0)
        return LINECALLSTATE_RINGBACK;
    if (strcmp(text, "CONNECTED") == 0)
        return LINECALLSTATE_CONNECTED;
    if (strcmp(text, "DISCONNECTED") == 0)
        return LINECALLSTATE_DISCONNECTED;
    return 0;
}

static void process_frame(char *frame)
{
    if (strncmp(frame, "EVENT\t", 6) != 0)
        return;

    char *id_text = frame + 6;
    char *state_text = strchr(id_text, '\t');
    if (!state_text)
        return;
    *state_text++ = '\0';

    char *number = strchr(state_text, '\t');
    if (!number)
        return;
    *number++ = '\0';

    uint32_t wire_id;
    DWORD state = decode_state(state_text);
    if (!state || !parse_id(id_text, &wire_id) || (*number && !valid_number(number)))
        return;

    Call *call = find_wire_id(wire_id);
    if (!call) {
        if (state != LINECALLSTATE_OFFERING || !(wire_id & INBOUND_BIT) ||
            !provider.event || !provider.line || active_calls())
            return;

        call = new_call(wire_id, number);
        if (!call)
            return;

        HDRVCALL handle = call->handle;
        HTAPICALL tapi_handle = NULL;
        set_call_state(call, LINECALLSTATE_OFFERING);
        provider.event(provider.tapi_line, NULL, LINE_NEWCALL, (DWORD_PTR)handle,
                       (DWORD_PTR)&tapi_handle, 0);
        call = find_call(handle);
        if (!call)
            return;
        if (!tapi_handle) {
            ZeroMemory(call, sizeof(*call));
            return;
        }
        call->tapi_handle = tapi_handle;
        notify_call_state(call);
        call = find_call(handle);
        if (call && provider.event && call->tapi_handle)
            provider.event(provider.tapi_line, call->tapi_handle, LINE_CALLINFO,
                           LINECALLINFOSTATE_CALLERID, 0, 0);
        notify_call_count();
        return;
    }

    if (state == LINECALLSTATE_DISCONNECTED)
        disconnect_call(call, LINEDISCONNECTMODE_UNKNOWN);
    else if (state == LINECALLSTATE_CONNECTED ||
             (state == LINECALLSTATE_RINGBACK && call->state == LINECALLSTATE_DIALING))
        change_call_state(call, state);
}

static void read_pipe(void)
{
    unsigned char bytes[512];
    DWORD read = 0;
    if (!ReadFile(provider.pipe, bytes, sizeof(bytes), &read, NULL)) {
        if (GetLastError() != ERROR_NO_DATA)
            close_pipe();
        return;
    }

    for (DWORD i = 0; i < read && pipe_connected(); ++i) {
        unsigned char byte = bytes[i];
        if (byte == '\n') {
            provider.frame[provider.frame_used] = '\0';
            provider.frame_used = 0;
            process_frame(provider.frame);
        } else if (provider.frame_used == MAX_FRAME - 1 ||
                   (byte != '\t' && (byte < 0x20 || byte > 0x7e))) {
            close_pipe();
            return;
        } else {
            provider.frame[provider.frame_used++] = (char)byte;
        }
    }
}

static DWORD WINAPI run_pipe(LPVOID stop_event)
{
    while (WaitForSingleObject((HANDLE)stop_event, 50) == WAIT_TIMEOUT) {
        lock_provider();
        if (WaitForSingleObject((HANDLE)stop_event, 0) != WAIT_TIMEOUT) {
            unlock_provider();
            break;
        }
        if (!pipe_connected()) {
            /* The peer may identify TAPISRV; it cannot impersonate the service. */
            HANDLE pipe = CreateFileW(pipe_name, GENERIC_READ | GENERIC_WRITE, 0, NULL,
                                      OPEN_EXISTING, SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                                      NULL);
            if (pipe != INVALID_HANDLE_VALUE) {
                DWORD mode = PIPE_READMODE_BYTE | PIPE_NOWAIT;
                if (SetNamedPipeHandleState(pipe, &mode, NULL, NULL)) {
                    provider.pipe = pipe;
                    notify_line_state(LINEDEVSTATE_CONNECTED | LINEDEVSTATE_INSERVICE);
                } else {
                    CloseHandle(pipe);
                }
            }
        }
        if (pipe_connected())
            read_pipe();
        unlock_provider();
    }
    return 0;
}

EXPORT TSPI_providerEnumDevices(DWORD permanent_id, LPDWORD lines, LPDWORD phones,
                                 HPROVIDER handle, LINEEVENT line_event, PHONEEVENT phone_event)
{
    (void)permanent_id;
    (void)handle;
    (void)line_event;
    (void)phone_event;
    *lines = 1;
    *phones = 0;
    return 0;
}

EXPORT TSPI_providerInit(DWORD version, DWORD permanent_id, DWORD line_base, DWORD phone_base,
                          DWORD_PTR lines, DWORD_PTR phones, ASYNC_COMPLETION completion,
                          LPDWORD options)
{
    (void)phone_base;
    if (version != TSPI_VERSION)
        return LINEERR_INCOMPATIBLEAPIVERSION;
    if (lines != 1 || phones != 0 || !completion)
        return LINEERR_OPERATIONFAILED;

    lock_provider();
    LONG result = 0;
    if (provider.worker) {
        result = LINEERR_NOMULTIPLEINSTANCE;
    } else {
        provider.stop = CreateEventW(NULL, TRUE, FALSE, NULL);
        if (provider.stop)
            provider.worker = CreateThread(NULL, 0, run_pipe, provider.stop, 0, NULL);
        if (provider.worker) {
            provider.device_id = line_base;
            provider.permanent_id = permanent_id;
            provider.completion = completion;
            *options = 0;
        } else {
            if (provider.stop)
                CloseHandle(provider.stop);
            provider.stop = NULL;
            result = LINEERR_RESOURCEUNAVAIL;
        }
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_providerShutdown(DWORD version, DWORD permanent_id)
{
    (void)version;
    (void)permanent_id;
    lock_provider();
    HANDLE worker = provider.worker;
    if (!worker) {
        unlock_provider();
        return 0;
    }

    provider.event = NULL;
    provider.completion = NULL;
    SetEvent(provider.stop);
    unlock_provider();
    WaitForSingleObject(worker, INFINITE);

    lock_provider();
    close_pipe();
    CloseHandle(provider.worker);
    CloseHandle(provider.stop);
    ZeroMemory(&provider, sizeof(provider));
    provider.pipe = INVALID_HANDLE_VALUE;
    unlock_provider();
    return 0;
}

static BOOL valid_device(DWORD device_id)
{
    return provider.worker && provider.device_id == device_id;
}

EXPORT TSPI_lineNegotiateTSPIVersion(DWORD device_id, DWORD low, DWORD high, LPDWORD version)
{
    lock_provider();
    BOOL valid_device_id = device_id == INITIALIZE_NEGOTIATION || valid_device(device_id);
    unlock_provider();
    if (!valid_device_id)
        return LINEERR_BADDEVICEID;
    if (low > TSPI_VERSION || high < TSPI_VERSION)
        return LINEERR_INCOMPATIBLEAPIVERSION;
    *version = TSPI_VERSION;
    return 0;
}

EXPORT TSPI_phoneNegotiateTSPIVersion(DWORD device_id, DWORD low, DWORD high, LPDWORD version)
{
    (void)device_id;
    (void)low;
    (void)high;
    (void)version;
    return PHONEERR_BADDEVICEID;
}

EXPORT TSPI_lineOpen(DWORD device_id, HTAPILINE tapi_line, LPHDRVLINE line, DWORD version,
                      LINEEVENT event)
{
    if (version != TSPI_VERSION)
        return LINEERR_INCOMPATIBLEAPIVERSION;

    lock_provider();
    LONG result = 0;
    if (!valid_device(device_id)) {
        result = LINEERR_BADDEVICEID;
    } else if (provider.line) {
        result = LINEERR_RESOURCEUNAVAIL;
    } else {
        provider.line = (HDRVLINE)new_handle();
        provider.tapi_line = tapi_line;
        provider.event = event;
        *line = provider.line;
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineClose(HDRVLINE line)
{
    lock_provider();
    LONG result = LINEERR_INVALLINEHANDLE;
    if (line && provider.line == line) {
        provider.event = NULL;
        for (size_t i = 0; i < CALL_SLOTS; ++i) {
            Call *call = &provider.calls[i];
            if (call->handle && call->state != LINECALLSTATE_IDLE)
                send_command("DROP", call->wire_id, NULL);
        }
        ZeroMemory(provider.calls, sizeof(provider.calls));
        provider.line = NULL;
        provider.tapi_line = NULL;
        provider.line_events = 0;
        provider.address_events = 0;
        result = 0;
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineCloseCall(HDRVCALL handle)
{
    lock_provider();
    LONG result = LINEERR_INVALCALLHANDLE;
    Call *call = find_call(handle);
    if (call) {
        if (call->state != LINECALLSTATE_IDLE && call->state != LINECALLSTATE_DISCONNECTED) {
            /* The app deallocated its handle. Keep the physical call until the SIP side ends it. */
            call->tapi_handle = NULL;
        } else {
            ZeroMemory(call, sizeof(*call));
        }
        result = 0;
    }
    unlock_provider();
    return result;
}

static LONG validate_line(HDRVLINE line)
{
    lock_provider();
    LONG result = line && provider.line == line ? 0 : (LONG)LINEERR_INVALLINEHANDLE;
    unlock_provider();
    return result;
}

static LONG validate_device(DWORD device_id)
{
    lock_provider();
    LONG result = valid_device(device_id) ? 0 : (LONG)LINEERR_BADDEVICEID;
    unlock_provider();
    return result;
}

EXPORT TSPI_lineMakeCall(DRV_REQUESTID request, HDRVLINE line, HTAPICALL tapi_call,
                          LPHDRVCALL handle, LPCWSTR destination, DWORD country,
                          LPLINECALLPARAMS const params)
{
    (void)country;
    char number[MAX_FRAME];
    if (!normalize_number(destination, number))
        return LINEERR_INVALADDRESS;
    if (params && params->dwBearerMode && params->dwBearerMode != LINEBEARERMODE_VOICE)
        return LINEERR_INVALBEARERMODE;
    if (params && params->dwMediaMode && params->dwMediaMode != LINEMEDIAMODE_INTERACTIVEVOICE)
        return LINEERR_INVALMEDIAMODE;
    if (params && params->dwAddressMode && params->dwAddressMode != LINEADDRESSMODE_ADDRESSID)
        return LINEERR_INVALADDRESSMODE;
    if (params && params->dwAddressID)
        return LINEERR_INVALADDRESSID;

    lock_provider();
    LONG result = LINEERR_RESOURCEUNAVAIL;
    if (!line || provider.line != line) {
        result = LINEERR_INVALLINEHANDLE;
    } else if (active_calls()) {
        result = LINEERR_INUSE;
    } else if (pipe_connected() && provider.completion) {
        if (++provider.next_wire_id == INBOUND_BIT)
            provider.next_wire_id = 1;
        Call *call = new_call(provider.next_wire_id, number);
        if (call) {
            if (send_command("DIAL", call->wire_id, number)) {
                HDRVCALL call_handle = call->handle;
                call->tapi_handle = tapi_call;
                set_call_state(call, LINECALLSTATE_DIALING);
                *handle = call_handle;
                provider.completion(request, 0);
                call = find_call(call_handle);
                if (call)
                    notify_call_state(call);
                notify_call_count();
                result = (LONG)request;
            } else {
                ZeroMemory(call, sizeof(*call));
            }
        }
    }
    unlock_provider();
    return result;
}

static LONG control_call(DRV_REQUESTID request, HDRVCALL handle, const char *command,
                         BOOL answer, DWORD data_size)
{
    if (data_size)
        return LINEERR_USERUSERINFOTOOBIG;

    lock_provider();
    LONG result = LINEERR_INVALCALLHANDLE;
    Call *call = find_call(handle);
    if (call && call->tapi_handle) {
        if (call->state == LINECALLSTATE_IDLE || call->state == LINECALLSTATE_DISCONNECTED ||
            call->action_pending || (answer && call->state != LINECALLSTATE_OFFERING)) {
            result = LINEERR_INVALCALLSTATE;
        } else if (provider.completion && send_command(command, call->wire_id, NULL)) {
            call->action_pending = TRUE;
            provider.completion(request, 0);
            result = (LONG)request;
        } else {
            result = LINEERR_RESOURCEUNAVAIL;
        }
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineAnswer(DRV_REQUESTID request, HDRVCALL call, LPCSTR data, DWORD size)
{
    (void)data;
    return control_call(request, call, "ANSWER", TRUE, size);
}

EXPORT TSPI_lineDrop(DRV_REQUESTID request, HDRVCALL call, LPCSTR data, DWORD size)
{
    (void)data;
    return control_call(request, call, "DROP", FALSE, size);
}

EXPORT TSPI_lineDial(DRV_REQUESTID request, HDRVCALL call, LPCWSTR number, DWORD country)
{
    (void)request;
    (void)call;
    (void)number;
    (void)country;
    return LINEERR_OPERATIONUNAVAIL;
}

typedef struct {
    DWORD total;
    DWORD needed;
    DWORD used;
} BufferHeader;

static LONG initialize_buffer(void *buffer, DWORD fixed)
{
    BufferHeader header;
    memcpy(&header.total, buffer, sizeof(header.total));
    if (header.total < sizeof(header))
        return LINEERR_STRUCTURETOOSMALL;

    header.needed = fixed;
    header.used = sizeof(header);
    if (header.total < fixed) {
        memcpy(buffer, &header, sizeof(header));
        return LINEERR_STRUCTURETOOSMALL;
    }

    ZeroMemory((char *)buffer + sizeof(header), fixed - sizeof(header));
    header.used = fixed;
    memcpy(buffer, &header, sizeof(header));
    return 0;
}

static void append_buffer(void *buffer, const void *value, DWORD length,
                          DWORD *size, DWORD *offset)
{
    BufferHeader header;
    memcpy(&header, buffer, sizeof(header));
    *size = 0;
    *offset = 0;
    header.needed += length;
    if (length <= header.total - header.used) {
        memcpy((char *)buffer + header.used, value, length);
        *offset = header.used;
        *size = length;
        header.used += length;
    }
    memcpy(buffer, &header, sizeof(header));
}

EXPORT TSPI_lineGetDevCaps(DWORD device_id, DWORD version, DWORD extension,
                            LPLINEDEVCAPS caps)
{
    if (version != TSPI_VERSION)
        return LINEERR_INCOMPATIBLEAPIVERSION;
    if (extension)
        return LINEERR_INCOMPATIBLEEXTVERSION;

    lock_provider();
    LONG result = valid_device(device_id) ? 0 : (LONG)LINEERR_BADDEVICEID;
    if (!result)
        result = initialize_buffer(caps, offsetof(LINEDEVCAPS, PermanentLineGuid));
    if (!result) {
        caps->dwPermanentLineID = (provider.permanent_id & 0xFFFFu) << 16;
        caps->dwStringFormat = STRINGFORMAT_UNICODE;
        caps->dwAddressModes = LINEADDRESSMODE_ADDRESSID;
        caps->dwNumAddresses = 1;
        caps->dwBearerModes = LINEBEARERMODE_VOICE;
        caps->dwMediaModes = LINEMEDIAMODE_INTERACTIVEVOICE;
        caps->dwDevCapFlags = LINEDEVCAPFLAGS_CLOSEDROP;
        caps->dwMaxNumActiveCalls = 1;
        caps->dwAnswerMode = LINEANSWERMODE_NONE;
        caps->dwRingModes = 1;
        caps->dwLineStates = LINE_STATES;
        caps->dwLineFeatures = LINEFEATURE_MAKECALL;
        append_buffer(caps, provider_name, sizeof(provider_name),
                      &caps->dwProviderInfoSize, &caps->dwProviderInfoOffset);
        append_buffer(caps, line_name, sizeof(line_name),
                      &caps->dwLineNameSize, &caps->dwLineNameOffset);
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineGetAddressCaps(DWORD device_id, DWORD address_id, DWORD version, DWORD extension,
                                LPLINEADDRESSCAPS caps)
{
    LONG result = validate_device(device_id);
    if (result)
        return result;
    if (address_id)
        return LINEERR_INVALADDRESSID;
    if (version != TSPI_VERSION)
        return LINEERR_INCOMPATIBLEAPIVERSION;
    if (extension)
        return LINEERR_INCOMPATIBLEEXTVERSION;

    result = initialize_buffer(caps, sizeof(*caps));
    if (!result) {
        caps->dwLineDeviceID = device_id;
        caps->dwAddressSharing = LINEADDRESSSHARING_PRIVATE;
        caps->dwAddressStates = LINEADDRESSSTATE_NUMCALLS;
        caps->dwCallInfoStates = LINECALLINFOSTATE_CALLERID | LINECALLINFOSTATE_APPSPECIFIC;
        caps->dwCallerIDFlags = LINECALLPARTYID_ADDRESS | LINECALLPARTYID_UNAVAIL;
        caps->dwCalledIDFlags = LINECALLPARTYID_ADDRESS | LINECALLPARTYID_UNAVAIL;
        caps->dwCallStates = CALL_STATES;
        caps->dwDisconnectModes = LINEDISCONNECTMODE_UNKNOWN | LINEDISCONNECTMODE_UNAVAIL;
        caps->dwMaxNumActiveCalls = 1;
        caps->dwCallFeatures = LINECALLFEATURE_ANSWER | LINECALLFEATURE_DROP;
        caps->dwAddressFeatures = LINEADDRFEATURE_MAKECALL;
        caps->dwAvailableMediaModes = LINEMEDIAMODE_INTERACTIVEVOICE;
    }
    return result;
}

EXPORT TSPI_lineGetNumAddressIDs(HDRVLINE line, LPDWORD count)
{
    LONG result = validate_line(line);
    if (!result)
        *count = 1;
    return result;
}

EXPORT TSPI_lineGetAddressID(HDRVLINE line, LPDWORD address_id, DWORD address_mode,
                              LPCWSTR address, DWORD size)
{
    LONG result = validate_line(line);
    if (result)
        return result;

    if (address_mode != LINEADDRESSMODE_DIALABLEADDR)
        return LINEERR_INVALADDRESSMODE;
    (void)address;
    (void)size;
    (void)address_id;
    return LINEERR_INVALADDRESS;
}

EXPORT TSPI_lineGetAddressStatus(HDRVLINE line, DWORD address_id, LPLINEADDRESSSTATUS status)
{
    if (address_id)
        return LINEERR_INVALADDRESSID;

    lock_provider();
    LONG result = line && provider.line == line ? 0 : (LONG)LINEERR_INVALLINEHANDLE;
    if (!result)
        result = initialize_buffer(status, sizeof(*status));
    if (!result) {
        status->dwNumInUse = status->dwNumActiveCalls = active_calls();
        if (pipe_connected() && !status->dwNumActiveCalls)
            status->dwAddressFeatures = LINEADDRFEATURE_MAKECALL;
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineGetLineDevStatus(HDRVLINE line, LPLINEDEVSTATUS status)
{
    lock_provider();
    LONG result = line && provider.line == line ? 0 : (LONG)LINEERR_INVALLINEHANDLE;
    if (!result && status->dwTotalSize < sizeof(*status))
        result = LINEERR_STRUCTURETOOSMALL;
    if (!result) {
        DWORD opens = status->dwNumOpens;
        DWORD modes = status->dwOpenMediaModes;
        initialize_buffer(status, sizeof(*status));
        status->dwNumOpens = opens;
        status->dwOpenMediaModes = modes;
        status->dwNumActiveCalls = active_calls();
        if (pipe_connected()) {
            status->dwDevStatusFlags = LINEDEVSTATUSFLAGS_CONNECTED | LINEDEVSTATUSFLAGS_INSERVICE;
            status->dwAvailableMediaModes = LINEMEDIAMODE_INTERACTIVEVOICE;
            if (!status->dwNumActiveCalls)
                status->dwLineFeatures = LINEFEATURE_MAKECALL;
        }
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineGetCallAddressID(HDRVCALL handle, LPDWORD address_id)
{
    lock_provider();
    LONG result = find_call(handle) ? 0 : (LONG)LINEERR_INVALCALLHANDLE;
    if (!result)
        *address_id = 0;
    unlock_provider();
    return result;
}

EXPORT TSPI_lineGetCallInfo(HDRVCALL handle, LPLINECALLINFO info)
{
    lock_provider();
    Call *call = find_call(handle);
    LONG result = call ? 0 : (LONG)LINEERR_INVALCALLHANDLE;
    /* TAPI owns the hLine, privilege counts, and other call metadata. */
    DWORD fixed = offsetof(LINECALLINFO, dwCallerIDAddressType);
    if (!result && info->dwTotalSize < fixed)
        result = LINEERR_STRUCTURETOOSMALL;
    if (!result) {
        info->dwNeededSize = info->dwUsedSize = fixed;

        BOOL inbound = (call->wire_id & INBOUND_BIT) != 0;
        info->dwLineDeviceID = provider.device_id;
        info->dwAddressID = 0;
        info->dwBearerMode = LINEBEARERMODE_VOICE;
        info->dwMediaMode = LINEMEDIAMODE_INTERACTIVEVOICE;
        info->dwCallStates |= CALL_STATES;
        info->dwAppSpecific = call->app_specific;
        info->dwCallID = call->wire_id;
        info->dwOrigin = inbound ? LINECALLORIGIN_INBOUND : LINECALLORIGIN_OUTBOUND;
        info->dwReason = LINECALLREASON_DIRECT;
        DWORD party_id_flags = call->number[0] ? LINECALLPARTYID_ADDRESS : LINECALLPARTYID_UNAVAIL;
        info->dwCallerIDFlags = inbound ? party_id_flags : LINECALLPARTYID_UNAVAIL;
        info->dwCalledIDFlags = inbound ? LINECALLPARTYID_UNAVAIL : party_id_flags;
        info->dwCallerIDSize = 0;
        info->dwCallerIDOffset = 0;
        info->dwCalledIDSize = 0;
        info->dwCalledIDOffset = 0;
        if (call->number[0]) {
            WCHAR number[MAX_FRAME];
            size_t length = strlen(call->number) + 1;
            for (size_t i = 0; i < length; ++i)
                number[i] = (WCHAR)call->number[i];
            append_buffer(info, number, (DWORD)(length * sizeof(WCHAR)),
                          inbound ? &info->dwCallerIDSize : &info->dwCalledIDSize,
                          inbound ? &info->dwCallerIDOffset : &info->dwCalledIDOffset);
        }
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineGetCallStatus(HDRVCALL handle, LPLINECALLSTATUS status)
{
    lock_provider();
    Call *call = find_call(handle);
    LONG result = call ? 0 : (LONG)LINEERR_INVALCALLHANDLE;
    if (!result && status->dwTotalSize < sizeof(*status))
        result = LINEERR_STRUCTURETOOSMALL;
    if (!result) {
        status->dwNeededSize = status->dwUsedSize = sizeof(*status);
        status->dwCallState = call->state;
        status->dwCallStateMode =
            call->state == LINECALLSTATE_DISCONNECTED ? call->disconnect_mode : 0;
        status->dwCallFeatures = 0;
        status->dwCallFeatures2 = 0;
        status->tStateEntryTime = call->entered;
        status->dwDevSpecificSize = 0;
        status->dwDevSpecificOffset = 0;
        if (pipe_connected() && !call->action_pending &&
            call->state != LINECALLSTATE_IDLE && call->state != LINECALLSTATE_DISCONNECTED) {
            status->dwCallFeatures = LINECALLFEATURE_DROP;
            if (call->state == LINECALLSTATE_OFFERING)
                status->dwCallFeatures |= LINECALLFEATURE_ANSWER;
        }
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineSetStatusMessages(HDRVLINE line, DWORD line_events, DWORD address_events)
{
    lock_provider();
    LONG result = LINEERR_INVALLINEHANDLE;
    if (line && provider.line == line) {
        provider.line_events = line_events;
        provider.address_events = address_events;
        result = 0;
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineSetAppSpecific(HDRVCALL handle, DWORD app_specific)
{
    lock_provider();
    Call *call = find_call(handle);
    LONG result = call ? 0 : (LONG)LINEERR_INVALCALLHANDLE;
    if (call) {
        call->app_specific = app_specific;
        if (provider.event && call->tapi_handle)
            provider.event(provider.tapi_line, call->tapi_handle, LINE_CALLINFO,
                           LINECALLINFOSTATE_APPSPECIFIC, 0, 0);
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineSetDefaultMediaDetection(HDRVLINE line, DWORD media_modes)
{
    LONG result = validate_line(line);
    if (!result && media_modes && !(media_modes & LINEMEDIAMODE_INTERACTIVEVOICE))
        result = LINEERR_INVALMEDIAMODE;
    return result;
}

EXPORT TSPI_lineConditionalMediaDetection(HDRVLINE line, DWORD media_modes,
                                           LPLINECALLPARAMS const params)
{
    (void)params;
    LONG result = validate_line(line);
    if (!result && (media_modes & ~LINEMEDIAMODE_INTERACTIVEVOICE))
        result = LINEERR_INVALMEDIAMODE;
    return result;
}

EXPORT TSPI_lineSetMediaMode(HDRVCALL handle, DWORD media_mode)
{
    lock_provider();
    LONG result = find_call(handle) ? 0 : (LONG)LINEERR_INVALCALLHANDLE;
    if (!result && media_mode != LINEMEDIAMODE_INTERACTIVEVOICE)
        result = LINEERR_INVALMEDIAMODE;
    unlock_provider();
    return result;
}

static BOOL supports_class(LPCWSTR device_class)
{
    return !device_class || !*device_class || _wcsicmp(device_class, line_class) == 0;
}

static LONG empty_config(LPVARSTRING config)
{
    LONG result = initialize_buffer(config, sizeof(*config));
    if (!result)
        config->dwStringFormat = STRINGFORMAT_BINARY;
    return result;
}

EXPORT TSPI_lineGetID(HDRVLINE line, DWORD address_id, HDRVCALL call, DWORD select, LPVARSTRING id,
                       LPCWSTR device_class, HANDLE target_process)
{
    (void)target_process;
    if (!device_class || _wcsicmp(device_class, line_class) != 0)
        return LINEERR_INVALDEVICECLASS;

    lock_provider();
    LONG result = 0;
    if (select != LINECALLSELECT_CALL && (!line || provider.line != line))
        result = LINEERR_INVALLINEHANDLE;
    else if (select == LINECALLSELECT_ADDRESS && address_id)
        result = LINEERR_INVALADDRESSID;
    else if (select == LINECALLSELECT_CALL && !find_call(call))
        result = LINEERR_INVALCALLHANDLE;
    else if (select != LINECALLSELECT_LINE && select != LINECALLSELECT_ADDRESS &&
             select != LINECALLSELECT_CALL)
        result = LINEERR_INVALCALLSELECT;

    if (!result)
        result = empty_config(id);
    if (!result)
        append_buffer(id, &provider.device_id, sizeof(provider.device_id),
                      &id->dwStringSize, &id->dwStringOffset);
    unlock_provider();
    return result;
}

EXPORT TSPI_lineGetDevConfig(DWORD device_id, LPVARSTRING config, LPCWSTR device_class)
{
    LONG result = validate_device(device_id);
    if (result)
        return result;
    if (!supports_class(device_class))
        return LINEERR_INVALDEVICECLASS;
    return empty_config(config);
}

EXPORT TSPI_lineSetDevConfig(DWORD device_id, LPVOID const config, DWORD size, LPCWSTR device_class)
{
    (void)config;
    LONG result = validate_device(device_id);
    if (result)
        return result;
    if (!supports_class(device_class))
        return LINEERR_INVALDEVICECLASS;
    return size == 0 ? 0 : (LONG)LINEERR_INVALPARAM;
}

EXPORT TSPI_lineGetIcon(DWORD device_id, LPCWSTR device_class, LPHICON icon)
{
    LONG result = validate_device(device_id);
    if (result)
        return result;
    if (!supports_class(device_class))
        return LINEERR_INVALDEVICECLASS;

    *icon = CopyIcon(LoadIconW(NULL, MAKEINTRESOURCEW(32512)));
    return *icon ? 0 : (LONG)LINEERR_RESOURCEUNAVAIL;
}

EXPORT TSPI_providerUIIdentify(LPWSTR name)
{
    HMODULE module;
    DWORD flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
                  GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    if (!GetModuleHandleExW(flags, provider_name, &module))
        return LINEERR_OPERATIONFAILED;

    DWORD length = GetModuleFileNameW(module, name, MAX_PATH);
    return length > 0 && length < MAX_PATH ? 0 : (LONG)LINEERR_OPERATIONFAILED;
}

EXPORT TSPI_providerInstall(HWND owner, DWORD permanent_id)
{
    (void)owner;
    (void)permanent_id;
    return 0;
}

EXPORT TSPI_providerRemove(HWND owner, DWORD permanent_id)
{
    (void)owner;
    (void)permanent_id;
    return 0;
}

EXPORT TSPI_providerConfig(HWND owner, DWORD permanent_id)
{
    (void)owner;
    (void)permanent_id;
    return LINEERR_OPERATIONUNAVAIL;
}

EXPORT TUISPI_providerInstall(TUISPIDLLCALLBACK callback, HWND owner, DWORD permanent_id)
{
    (void)callback;
    return TSPI_providerInstall(owner, permanent_id);
}

EXPORT TUISPI_providerRemove(TUISPIDLLCALLBACK callback, HWND owner, DWORD permanent_id)
{
    (void)callback;
    return TSPI_providerRemove(owner, permanent_id);
}

EXPORT TUISPI_providerConfig(TUISPIDLLCALLBACK callback, HWND owner, DWORD permanent_id)
{
    (void)callback;
    return TSPI_providerConfig(owner, permanent_id);
}

EXPORT TUISPI_lineConfigDialog(TUISPIDLLCALLBACK callback, DWORD device_id, HWND owner,
                               LPCWSTR device_class)
{
    (void)callback;
    (void)device_id;
    (void)owner;
    return supports_class(device_class) ? (LONG)LINEERR_OPERATIONUNAVAIL :
                                          (LONG)LINEERR_INVALDEVICECLASS;
}

EXPORT TUISPI_lineConfigDialogEdit(TUISPIDLLCALLBACK callback, DWORD device_id, HWND owner,
                                   LPCWSTR device_class, LPVOID const input, DWORD size,
                                   LPVARSTRING output)
{
    (void)callback;
    (void)device_id;
    (void)owner;
    (void)input;
    if (!supports_class(device_class))
        return LINEERR_INVALDEVICECLASS;
    return size == 0 ? empty_config(output) : (LONG)LINEERR_INVALPARAM;
}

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
#define CALL_SLOTS 16u /* Also retain idle handles until TSPI_lineCloseCall. */
#define CALL_LIMIT 2u
/* A third TAPI appearance is the local conference parent. Its ID is outside
 * the ranges allocated to real dialogs and never travels over the pipe. */
#define CONF_ID UINT32_C(0x3fffffff)
#define PARTIES 3u
#define OP_TIMEOUT_MS 120000u
#define INBOUND_BIT UINT32_C(0x80000000)
#define CALL_STATES (LINECALLSTATE_IDLE | LINECALLSTATE_OFFERING | LINECALLSTATE_DIALING | \
                     LINECALLSTATE_RINGBACK | LINECALLSTATE_CONNECTED | LINECALLSTATE_DISCONNECTED | \
                     LINECALLSTATE_DIALTONE | LINECALLSTATE_ONHOLD | LINECALLSTATE_ONHOLDPENDTRANSFER | \
                     LINECALLSTATE_CONFERENCED | LINECALLSTATE_ONHOLDPENDCONF)
#define CALL_FEATURES (LINECALLFEATURE_ANSWER | LINECALLFEATURE_DROP | LINECALLFEATURE_HOLD | \
                       LINECALLFEATURE_UNHOLD | LINECALLFEATURE_SWAPHOLD | LINECALLFEATURE_DIAL | \
                       LINECALLFEATURE_BLINDTRANSFER | LINECALLFEATURE_SETUPTRANSFER | \
                       LINECALLFEATURE_COMPLETETRANSF | LINECALLFEATURE_SETUPCONF | \
                       LINECALLFEATURE_ADDTOCONF | LINECALLFEATURE_REMOVEFROMCONF)
#define TRANSFER_FEATURES (LINECALLFEATURE2_TRANSFERNORM | LINECALLFEATURE2_TRANSFERCONF)
#define LINE_STATES (LINEDEVSTATE_CONNECTED | LINEDEVSTATE_DISCONNECTED | LINEDEVSTATE_INSERVICE | \
                     LINEDEVSTATE_OUTOFSERVICE | LINEDEVSTATE_NUMCALLS)

#ifdef SIP_TAPI_TEST_PIPE
static const WCHAR pipe_name[] = L"\\\\.\\pipe\\Streetblock.SipTapi.test";
#else
static const WCHAR pipe_name[] = L"\\\\.\\pipe\\Streetblock.SipTapi.v3";
#endif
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
    BOOL dropping;
    BOOL retired;
    BOOL transfer_ended;
    DRV_REQUESTID drop_request;
    ULONGLONG drop_started;
    HDRVCALL related;
    BOOL consultation;
    BOOL joining;
    DWORD last_features;
    char number[MAX_FRAME];
} Call;

/* The SIP controller serializes changes to audio focus and transfers. A
 * separate serial keeps late results from completing a reused TAPI request. */
typedef enum {
    NONE, CONTROL, SETUP, TRANSFER, CANCEL_CONSULT,
    SETUP_CONF, MERGE_CONF, ADD_CONF, SPLIT_CONF
} Operation;
typedef struct {
    Operation operation;
    uint32_t serial;
    DRV_REQUESTID request;
    HDRVCALL call;
    HDRVCALL other;
    ULONGLONG started;
} Pending;

typedef struct {
    HANDLE stop;
    HANDLE worker;
    HANDLE pipe;
    BOOL ready;
    HDRVCALL retrieve;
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
    uint32_t next_serial;
    Pending pending;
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
        if (provider.calls[i].handle == handle && !provider.calls[i].retired)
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

static BOOL live(const Call *call)
{
    return call && call->handle && call->state && call->state != LINECALLSTATE_IDLE &&
           call->state != LINECALLSTATE_DISCONNECTED;
}

static Call *conference_parent(void)
{
    Call *parent = find_wire_id(CONF_ID);
    return parent && parent->state != LINECALLSTATE_DISCONNECTED ? parent : NULL;
}

static BOOL held(const Call *call)
{
    return call && (call->state == LINECALLSTATE_ONHOLD ||
                    call->state == LINECALLSTATE_ONHOLDPENDTRANSFER);
}

typedef struct {
    DWORD active, held, pending, reserved;
} Counts;

static Counts counts(void)
{
    Counts result = {0};
    for (size_t i = 0; i < CALL_SLOTS; ++i) {
        const Call *call = &provider.calls[i];
        if (!call->handle || call->state == LINECALLSTATE_IDLE)
            continue;
        if (call->wire_id != CONF_ID)
            ++result.reserved;
        if (!call->state) /* Unconfirmed consultation handle. */
            continue;
        if (call->state == LINECALLSTATE_ONHOLD)
            ++result.held;
        else if (call->state == LINECALLSTATE_ONHOLDPENDTRANSFER ||
                 call->state == LINECALLSTATE_ONHOLDPENDCONF)
            ++result.pending;
        else
            ++result.active;
    }
    return result;
}

static Call *other_call(const Call *call)
{
    for (size_t i = 0; i < CALL_SLOTS; ++i) {
        Call *other = &provider.calls[i];
        if (other != call && other->wire_id != CONF_ID && live(other))
            return other;
    }
    return NULL;
}

static BOOL pipe_connected(void)
{
    return provider.pipe != INVALID_HANDLE_VALUE;
}

static BOOL can_dial(void)
{
    const Call *first = other_call(NULL);
    return provider.ready && !provider.pending.operation && !conference_parent() &&
           counts().reserved < CALL_LIMIT &&
           (!first || (!first->dropping &&
                       (first->state == LINECALLSTATE_CONNECTED || first->state == LINECALLSTATE_ONHOLD)));
}

static DWORD features(const Call *call)
{
    if (!provider.ready || !live(call) || call->dropping || !call->tapi_handle)
        return 0;
    DWORD flags = LINECALLFEATURE_DROP;
    const Call *other = other_call(call);
    if (provider.pending.operation || (other && other->dropping))
        return flags;
    const Call *parent = conference_parent();
    if (live(parent)) {
        if (parent->dropping)
            return 0;
        if (parent->state == LINECALLSTATE_ONHOLDPENDCONF) {
            const Call *consult = find_call(parent->related);
            if (call == parent && live(consult) && !consult->dropping)
                flags |= LINECALLFEATURE_UNHOLD;
            if (call == consult && call->state == LINECALLSTATE_DIALTONE)
                flags |= LINECALLFEATURE_DIAL;
            if ((call == parent || call == consult) && live(consult) &&
                !consult->dropping && consult->state == LINECALLSTATE_CONNECTED)
                flags |= LINECALLFEATURE_ADDTOCONF;
        } else if (call->state == LINECALLSTATE_CONFERENCED && other &&
                   other->state == LINECALLSTATE_CONFERENCED) {
            flags |= LINECALLFEATURE_REMOVEFROMCONF;
        }
        return flags;
    }
    if (call->state == LINECALLSTATE_OFFERING) {
        if (!other || held(other) || other->state == LINECALLSTATE_CONNECTED ||
            other->state == LINECALLSTATE_OFFERING)
            flags |= LINECALLFEATURE_ANSWER;
    } else if (call->state == LINECALLSTATE_DIALTONE) {
        flags |= LINECALLFEATURE_DIAL;
    } else if (call->state == LINECALLSTATE_CONNECTED || held(call)) {
        BOOL pair = other && ((held(other) && call->state == LINECALLSTATE_CONNECTED) ||
                              (other->state == LINECALLSTATE_CONNECTED && held(call)));
        if (!call->related)
            flags |= LINECALLFEATURE_BLINDTRANSFER;
        if (pair) {
            flags |= LINECALLFEATURE_SWAPHOLD;
            if (!call->consultation)
                flags |= LINECALLFEATURE_COMPLETETRANSF;
        }
        if (call->state == LINECALLSTATE_CONNECTED) {
            if (!other || other->state == LINECALLSTATE_OFFERING)
                flags |= LINECALLFEATURE_HOLD;
            if (!other && can_dial())
                flags |= LINECALLFEATURE_SETUPTRANSFER | LINECALLFEATURE_SETUPCONF;
        } else if (!other || other->state == LINECALLSTATE_OFFERING ||
                   call->state == LINECALLSTATE_ONHOLDPENDTRANSFER ||
                   held(other)) {
            flags |= LINECALLFEATURE_UNHOLD;
        }
    }
    return flags;
}

static uint32_t outbound_id(void)
{
    do {
        if (++provider.next_wire_id == CONF_ID)
            provider.next_wire_id = 1;
    } while (find_wire_id(provider.next_wire_id));
    return provider.next_wire_id;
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

static DWORD state_mode(const Call *call)
{
    if (call->state == LINECALLSTATE_DISCONNECTED)
        return call->disconnect_mode;
    return call->state == LINECALLSTATE_DIALTONE ? LINEDIALTONEMODE_NORMAL : 0;
}

static void notify_call_state(Call *call)
{
    if (provider.event && call->tapi_handle) {
        DWORD_PTR mode = state_mode(call);
        if (call->state == LINECALLSTATE_CONFERENCED) {
            const Call *parent = conference_parent();
            if (!live(parent) || !parent->tapi_handle)
                return;
            mode = (DWORD_PTR)parent->tapi_handle;
        }
        call->last_features = features(call);
        provider.event(provider.tapi_line, call->tapi_handle, LINE_CALLSTATE, call->state, mode,
                       LINEMEDIAMODE_INTERACTIVEVOICE);
    }
}

/* State may stay the same while the other leg changes the available buttons. */
static void refresh_features(void)
{
    for (size_t i = 0; i < CALL_SLOTS; ++i) {
        Call *call = &provider.calls[i];
        if (live(call) && call->last_features != features(call))
            notify_call_state(call);
    }
}

static void call_info(Call *call, DWORD changes)
{
    if (call && provider.event && call->tapi_handle)
        provider.event(provider.tapi_line, call->tapi_handle, LINE_CALLINFO, changes, 0, 0);
}

static void set_call_state(Call *call, DWORD state)
{
    call->state = state;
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
    if (call->retired) {
        ZeroMemory(call, sizeof(*call));
        notify_call_count();
        return;
    }
    HDRVCALL handle = call->handle;
    call->disconnect_mode = mode;
    change_call_state(call, LINECALLSTATE_DISCONNECTED);
    call = find_call(handle);
    if (call && call->drop_request && provider.completion) {
        DRV_REQUESTID request = call->drop_request;
        call->drop_request = 0;
        provider.completion(request, mode == LINEDISCONNECTMODE_UNAVAIL ?
                            (LONG)LINEERR_OPERATIONFAILED : 0);
        call = find_call(handle);
    }
    if (call) {
        if (call->tapi_handle)
            change_call_state(call, LINECALLSTATE_IDLE);
        else
            ZeroMemory(call, sizeof(*call));
    }
    notify_call_count();
}

static void finish_request(BOOL success);
static void end_call(Call *call);

static void close_pipe(void)
{
    if (!pipe_connected())
        return;

    CloseHandle(provider.pipe);
    provider.pipe = INVALID_HANDLE_VALUE;
    provider.ready = FALSE;
    provider.retrieve = NULL;
    provider.frame_used = 0;
    finish_request(FALSE);
    for (size_t i = 0; i < CALL_SLOTS; ++i) {
        Call *call = &provider.calls[i];
        if (live(call))
            disconnect_call(call, LINEDISCONNECTMODE_UNAVAIL);
    }
    notify_line_state(LINEDEVSTATE_DISCONNECTED | LINEDEVSTATE_OUTOFSERVICE);
}

static BOOL send_command(uint32_t serial, const char *verb, uint32_t id, const char *arg)
{
    char buffer[MAX_FRAME];
    if (!pipe_connected())
        return FALSE;
    int offset = serial ? snprintf(buffer, sizeof(buffer), "REQ\t%lu\t", (unsigned long)serial) : 0;
    if (offset < 0 || (size_t)offset >= sizeof(buffer))
        return FALSE;
    int length = snprintf(buffer + offset, sizeof(buffer) - offset, "%s\t%lu%s%s\n", verb,
                          (unsigned long)id, arg ? "\t" : "", arg ? arg : "");
    if (length <= 0 || (size_t)length >= sizeof(buffer) - offset)
        return FALSE;

    DWORD written = 0;
    DWORD size = (DWORD)(length + offset);
    if (!WriteFile(provider.pipe, buffer, size, &written, NULL) || written != size) {
        close_pipe();
        return FALSE;
    }
    return TRUE;
}

static LONG begin_request(Operation operation, DRV_REQUESTID request, const char *verb,
                          Call *call, Call *other, const char *arg)
{
    if (provider.pending.operation || !provider.completion)
        return LINEERR_INUSE;
    if (++provider.next_serial == 0)
        ++provider.next_serial;
    if (!send_command(provider.next_serial, verb, call->wire_id, arg))
        return LINEERR_RESOURCEUNAVAIL;
    Pending pending = { operation, provider.next_serial, request, call->handle,
                        other ? other->handle : NULL, GetTickCount64() };
    provider.pending = pending;
    refresh_features();
    return (LONG)request;
}

/* The conference appearance has no SIP dialog. TAPI supplies its handle
 * for application requests. A CLI join or a fresh snapshot uses LINE_NEWCALL. */
static Call *adopt_call(Call *call)
{
    HDRVCALL handle = call->handle;
    HTAPICALL tapi_handle = NULL;
    provider.event(provider.tapi_line, NULL, LINE_NEWCALL, (DWORD_PTR)handle,
                   (DWORD_PTR)&tapi_handle, 0);
    call = find_call(handle);
    if (call) {
        if (!tapi_handle) {
            ZeroMemory(call, sizeof(*call));
            return NULL;
        }
        call->tapi_handle = tapi_handle;
    }
    return call;
}

static void show_conference(Call *first, Call *second, Call *parent)
{
    if (!live(first) || !live(second) || !parent || parent->dropping)
        return;

    HDRVCALL members[] = { first->handle, second->handle };
    first->joining = second->joining = FALSE;
    first->related = second->related = parent->related = NULL;
    first->consultation = second->consultation = FALSE;
    set_call_state(first, LINECALLSTATE_CONFERENCED);
    set_call_state(second, LINECALLSTATE_CONFERENCED);
    change_call_state(parent, LINECALLSTATE_CONNECTED);
    for (size_t i = 0; i < ARRAYSIZE(members); ++i) {
        Call *member = find_call(members[i]);
        if (live(member)) {
            notify_call_state(member);
            call_info(find_call(members[i]), LINECALLINFOSTATE_RELATEDCALLID);
        }
    }
}

static void mark_conferenced(Call *call)
{
    /* A closed handle stays in the wire table until DISCONNECTED. Late
     * events for it must not allocate a new conference appearance. */
    if (!live(call) || call->retired || call->dropping)
        return;
    call->joining = TRUE;
    if (provider.pending.operation == MERGE_CONF || provider.pending.operation == ADD_CONF)
        return; /* Both state frames precede the matching RESULT. */
    Call *other = other_call(call);
    if (!other || !other->joining || other->retired || other->dropping)
        return;
    HDRVCALL first = call->handle, second = other->handle;
    Call *parent = conference_parent();
    if (!parent) {
        parent = new_call(CONF_ID, "");
        if (!parent || !provider.event || !(parent = adopt_call(parent))) {
            /* No handle for the reported bridge. Reconnect for a snapshot
             * instead of presenting it as two private calls. */
            close_pipe();
            return;
        }
    }
    show_conference(find_call(first), find_call(second), parent);
}

/* Both dialogs independently report their actual post-conference states.
 * A dropped parent stays alive until both dialogs have finished. */
static void retire_empty_conference(void)
{
    Call *parent = conference_parent();
    if (!live(parent))
        return;
    for (size_t i = 0; i < CALL_SLOTS; ++i) {
        Call *member = &provider.calls[i];
        if (member != parent && live(member) &&
            (parent->dropping || member->state == LINECALLSTATE_CONFERENCED))
            return;
    }
    disconnect_call(parent, LINEDISCONNECTMODE_UNKNOWN);
}

static void finish_request(BOOL success)
{
    Pending pending = provider.pending;
    if (!pending.operation)
        return;
    ZeroMemory(&provider.pending, sizeof(provider.pending));
    Call *call = find_call(pending.call);
    Call *other = find_call(pending.other);
    Call *parent = conference_parent();
    HDRVCALL parent_handle = parent ? parent->handle : NULL;
    BOOL setup = pending.operation == SETUP || pending.operation == SETUP_CONF;
    BOOL joining = pending.operation == MERGE_CONF || pending.operation == ADD_CONF;
    if (setup) {
        success = success && held(call) && !call->dropping && other && !other->state &&
                  (pending.operation != SETUP_CONF || (parent && !parent->state));
        if (success) {
            call->related = other->handle;
            call->consultation = FALSE;
            other->related = call->handle;
            other->consultation = TRUE;
            if (pending.operation == SETUP_CONF)
                parent->related = other->handle;
            else
                set_call_state(call, LINECALLSTATE_ONHOLDPENDTRANSFER);
        } else {
            if (other)
                ZeroMemory(other, sizeof(*other));
            if (pending.operation == SETUP_CONF && parent && !parent->state)
                ZeroMemory(parent, sizeof(*parent));
        }
    } else if (joining) {
        success = success && live(call) && live(other) && parent && !parent->dropping &&
                  call->joining && other->joining && !call->dropping && !other->dropping;
        if (!success && pending.operation == MERGE_CONF && parent && !parent->state)
            ZeroMemory(parent, sizeof(*parent));
    } else if (pending.operation == SPLIT_CONF) {
        success = success && held(call) && live(other) && other->state == LINECALLSTATE_CONNECTED;
    } else if (pending.operation == TRANSFER && success) {
        /* Either BYE may precede the result. Never resume the other party. */
        if (live(call))
            call->dropping = TRUE;
        if (live(other))
            other->dropping = TRUE;
    }
    if (provider.retrieve) {
        Call *original = find_call(provider.retrieve);
        provider.retrieve = NULL;
        if (provider.line && provider.ready && held(original) && !original->dropping &&
            !other_call(original))
            begin_request(CONTROL, 0, "RESUME", original, NULL, NULL);
    }
    if (pending.request && provider.completion)
        provider.completion(pending.request, success ? 0 : (LONG)LINEERR_OPERATIONFAILED);
    if (pending.operation == TRANSFER) {
        /* An early BYE must not expose IDLE (which can retire the handle)
         * before TAPI has received the final REFER result. */
        call = find_call(pending.call);
        if (live(call) && call->transfer_ended)
            end_call(call);
        other = find_call(pending.other);
        if (live(other) && other->transfer_ended)
            end_call(other);
    }
    if (joining && success) {
        show_conference(find_call(pending.call), find_call(pending.other), find_call(parent_handle));
    } else if (joining && provider.line && pipe_connected()) {
        /* A concurrent console join may have won the race. Its state
         * frames remain authoritative even when our request failed. Use
         * LINE_NEWCALL instead of exposing a rejected merge handle. */
        call = find_call(pending.call);
        if (call && call->joining)
            mark_conferenced(call);
    }
    if (setup && success) {
        /* TSPI forbids events or counts for new handles before completion. */
        if (pending.operation == SETUP_CONF) {
            parent = find_call(parent_handle);
            if (parent)
                change_call_state(parent, LINECALLSTATE_ONHOLDPENDCONF);
        }
        other = find_call(pending.other);
        if (other && !other->state)
            change_call_state(other, LINECALLSTATE_DIALTONE);
        call = find_call(pending.call);
        if (live(call)) {
            if (pending.operation == SETUP_CONF && live(conference_parent()))
                set_call_state(call, LINECALLSTATE_CONFERENCED);
            notify_call_state(call);
            call_info(find_call(pending.call), LINECALLINFOSTATE_RELATEDCALLID);
        }
    }
    notify_call_count();
    refresh_features();
}

/* A cancelled consultation retrieves the original only after the second
 * dialog is gone. During REFER, the SIP controller owns both dialogs. */
static void end_call(Call *call)
{
    HDRVCALL related = call->related;
    BOOL consultation = call->consultation;
    Call *peer = find_call(related);
    Call *parent = conference_parent();
    if (consultation && live(parent) && parent->state == LINECALLSTATE_ONHOLDPENDCONF &&
        live(peer) && peer->state == LINECALLSTATE_CONFERENCED)
        set_call_state(peer, LINECALLSTATE_ONHOLD); /* Held during conference setup. */
    if (peer) {
        peer->related = NULL;
        peer->consultation = FALSE;
    }
    call->related = NULL;
    BOOL cancelled = provider.pending.operation == CANCEL_CONSULT &&
                     provider.pending.other == call->handle;
    BOOL transferring = call->transfer_ended || provider.pending.operation == TRANSFER;
    DRV_REQUESTID request = cancelled ? provider.pending.request : 0;
    if (cancelled)
        ZeroMemory(&provider.pending, sizeof(provider.pending));
    if (consultation && held(peer) && !peer->dropping && !transferring) {
        set_call_state(peer, LINECALLSTATE_ONHOLD);
        if (provider.pending.operation) {
            /* The consultation ended while an earlier swap was in flight. */
            provider.retrieve = peer->handle;
        } else if (begin_request(CONTROL, request, "RESUME", peer, NULL, NULL) < 0 &&
                   request && provider.completion) {
            provider.completion(request, LINEERR_OPERATIONFAILED);
        }
    } else if (request && provider.completion) {
        provider.completion(request, LINEERR_OPERATIONFAILED);
    }
    if (live(call))
        disconnect_call(call, LINEDISCONNECTMODE_UNKNOWN);
    peer = find_call(related);
    if (live(peer)) {
        if (peer->state == LINECALLSTATE_DIALTONE) {
            disconnect_call(peer, LINEDISCONNECTMODE_UNKNOWN);
        } else {
            if (peer->state == LINECALLSTATE_ONHOLDPENDTRANSFER)
                set_call_state(peer, LINECALLSTATE_ONHOLD);
            notify_call_state(peer);
            call_info(find_call(related), LINECALLINFOSTATE_RELATEDCALLID);
        }
    }
    retire_empty_conference();
    refresh_features();
}

/* Never send the synthetic parent ID to SIP. With CONFDROP, closing or
 * dropping the parent ends both dialogs, even during consultation setup. */
static LONG drop_conference(Call *parent, DRV_REQUESTID request)
{
    parent->dropping = TRUE;
    for (size_t i = 0; i < CALL_SLOTS; ++i) {
        Call *member = &provider.calls[i];
        if (member == parent || !live(member) || member->dropping)
            continue;
        member->dropping = TRUE;
        if (member->state != LINECALLSTATE_DIALTONE &&
            !send_command(0, "DROP", member->wire_id, NULL))
            return LINEERR_RESOURCEUNAVAIL;
    }
    parent->drop_request = request;
    parent->drop_started = GetTickCount64();
    Call *consult = find_call(parent->related);
    if (consult && consult->state == LINECALLSTATE_DIALTONE)
        end_call(consult);
    retire_empty_conference();
    refresh_features();
    return (LONG)request;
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
    if (length < 3 || length > 20)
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
    if (strcmp(text, "HELD") == 0)
        return LINECALLSTATE_ONHOLD;
    if (strcmp(text, "CONFERENCED") == 0)
        return LINECALLSTATE_CONFERENCED;
    if (strcmp(text, "CONNECTED") == 0)
        return LINECALLSTATE_CONNECTED;
    if (strcmp(text, "DISCONNECTED") == 0)
        return LINECALLSTATE_DISCONNECTED;
    return 0;
}

static void process_frame(char *frame)
{
    if (!strcmp(frame, "READY")) {
        /* The complete snapshot reserves its wire IDs before new dialing. */
        provider.ready = TRUE;
        notify_line_state(LINEDEVSTATE_CONNECTED | LINEDEVSTATE_INSERVICE);
        notify_call_count();
        refresh_features();
        return;
    }
    if (strncmp(frame, "RESULT\t", 7) == 0) {
        char *status = strchr(frame + 7, '\t');
        uint32_t serial;
        if (!status)
            return;
        *status++ = '\0';
        if (parse_id(frame + 7, &serial) && serial == provider.pending.serial &&
            (!strcmp(status, "OK") || !strcmp(status, "ERROR")))
            finish_request(!strcmp(status, "OK"));
        return;
    }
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
    if (!state || !parse_id(id_text, &wire_id) || wire_id == CONF_ID ||
        (*number && !valid_number(number)))
        return;

    Call *call = find_wire_id(wire_id);
    if (!call) {
        if (state == LINECALLSTATE_DISCONNECTED ||
            (state == LINECALLSTATE_OFFERING && !(wire_id & INBOUND_BIT)) ||
            !provider.event || !provider.line)
            return;

        /* A reserved consultation has no SIP dialog yet, but occupies a slot. */
        if (counts().reserved >= CALL_LIMIT || !(call = new_call(wire_id, number))) {
            if (state == LINECALLSTATE_OFFERING)
                send_command(0, "DROP", wire_id, NULL);
            return;
        }

        HDRVCALL handle = call->handle;
        set_call_state(call, state);
        call = adopt_call(call);
        if (!call) {
            if (state == LINECALLSTATE_OFFERING)
                send_command(0, "DROP", wire_id, NULL);
            return;
        }
        if (state == LINECALLSTATE_CONFERENCED)
            mark_conferenced(call);
        else
            notify_call_state(call);
        call = find_call(handle);
        call_info(call, (wire_id & INBOUND_BIT) ? LINECALLINFOSTATE_CALLERID :
                                                   LINECALLINFOSTATE_CALLEDID);
        notify_call_count();
        refresh_features();
        return;
    }

    if (!live(call))
        return;
    if (state == LINECALLSTATE_CONFERENCED) {
        mark_conferenced(call);
        notify_call_count();
        refresh_features();
    } else if (state == LINECALLSTATE_DISCONNECTED) {
        if (provider.pending.operation == TRANSFER &&
            (provider.pending.call == call->handle || provider.pending.other == call->handle)) {
            call->transfer_ended = TRUE;
            call->dropping = TRUE;
            refresh_features();
        } else {
            end_call(call);
        }
    } else if (state == LINECALLSTATE_CONNECTED || state == LINECALLSTATE_ONHOLD ||
               (state == LINECALLSTATE_RINGBACK && call->state == LINECALLSTATE_DIALING)) {
        if (state == LINECALLSTATE_ONHOLD && call->related && !call->consultation &&
            !conference_parent())
            state = LINECALLSTATE_ONHOLDPENDTRANSFER;
        BOOL leaving = call->state == LINECALLSTATE_CONFERENCED;
        HDRVCALL handle = call->handle;
        call->joining = FALSE;
        change_call_state(call, state);
        if (leaving) {
            call_info(find_call(handle), LINECALLINFOSTATE_RELATEDCALLID);
            retire_empty_conference();
        }
        notify_call_count();
        refresh_features();
    }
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
        if (provider.line && !pipe_connected()) {
            /* The peer may identify TAPISRV; it cannot impersonate the service. */
            HANDLE pipe = CreateFileW(pipe_name, GENERIC_READ | GENERIC_WRITE, 0, NULL,
                                      OPEN_EXISTING, SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                                      NULL);
            if (pipe != INVALID_HANDLE_VALUE) {
                DWORD mode = PIPE_READMODE_BYTE | PIPE_NOWAIT;
                if (SetNamedPipeHandleState(pipe, &mode, NULL, NULL)) {
                    provider.pipe = pipe;
                    provider.ready = FALSE;
                } else {
                    CloseHandle(pipe);
                }
            }
        }
        if (pipe_connected())
            read_pipe();
        if (provider.pending.operation &&
            GetTickCount64() - provider.pending.started >= OP_TIMEOUT_MS)
            finish_request(FALSE);
        for (size_t i = 0; i < CALL_SLOTS; ++i) {
            Call *call = &provider.calls[i];
            if (call->drop_request && GetTickCount64() - call->drop_started >= OP_TIMEOUT_MS) {
                /* Recover from a lost terminal event with a fresh snapshot. */
                close_pipe();
                break;
            }
        }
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
    provider.line = NULL;
    close_pipe();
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
        provider.line = NULL;
        finish_request(FALSE);
        for (size_t i = 0; i < CALL_SLOTS; ++i) {
            Call *call = &provider.calls[i];
            if (live(call) && call->wire_id != CONF_ID && !call->dropping &&
                call->state != LINECALLSTATE_DIALTONE)
                send_command(0, "DROP", call->wire_id, NULL);
        }
        close_pipe();
        ZeroMemory(provider.calls, sizeof(provider.calls));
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
        /* Invalidate the public handle immediately. Retain the wire ID until
         * DISCONNECTED so a late state cannot recreate this call as new. */
        call->retired = TRUE;
        call->tapi_handle = NULL;
        if (call->drop_request && provider.completion) {
            DRV_REQUESTID request = call->drop_request;
            call->drop_request = 0;
            provider.completion(request, call->state == LINECALLSTATE_DISCONNECTED ?
                                0 : (LONG)LINEERR_OPERATIONFAILED);
        }
        if (provider.pending.call == handle || provider.pending.other == handle ||
            (call->wire_id == CONF_ID && live(call) &&
             (provider.pending.operation == ADD_CONF || provider.pending.operation == SPLIT_CONF)))
            finish_request(FALSE);
        if (call->transfer_ended && live(call)) {
            end_call(call);
        } else if (!live(call)) {
            ZeroMemory(call, sizeof(*call));
        } else if (call->wire_id == CONF_ID) {
            if (!call->dropping)
                drop_conference(call, 0);
        } else if (call->state == LINECALLSTATE_DIALTONE) {
            end_call(call);
        } else if (!call->dropping) {
            call->dropping = TRUE;
            send_command(0, "DROP", call->wire_id, NULL);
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

static LONG validate_params(LPLINECALLPARAMS const params)
{
    if (params && params->dwBearerMode && params->dwBearerMode != LINEBEARERMODE_VOICE)
        return LINEERR_INVALBEARERMODE;
    if (params && params->dwMediaMode && params->dwMediaMode != LINEMEDIAMODE_INTERACTIVEVOICE)
        return LINEERR_INVALMEDIAMODE;
    if (params && params->dwAddressMode && params->dwAddressMode != LINEADDRESSMODE_ADDRESSID)
        return LINEERR_INVALADDRESSMODE;
    if (params && params->dwAddressID)
        return LINEERR_INVALADDRESSID;

    return 0;
}

EXPORT TSPI_lineMakeCall(DRV_REQUESTID request, HDRVLINE line, HTAPICALL tapi_call,
                          LPHDRVCALL handle, LPCWSTR destination, DWORD country,
                          LPLINECALLPARAMS const params)
{
    (void)country;
    char number[MAX_FRAME];
    if (!normalize_number(destination, number))
        return LINEERR_INVALADDRESS;
    LONG validation = validate_params(params);
    if (validation)
        return validation;

    lock_provider();
    LONG result = LINEERR_RESOURCEUNAVAIL;
    if (!line || provider.line != line) {
        result = LINEERR_INVALLINEHANDLE;
    } else if (provider.ready && !can_dial()) {
        result = LINEERR_INUSE;
    } else if (provider.ready && provider.completion) {
        Call *call = new_call(outbound_id(), number);
        if (call) {
            if (send_command(0, "DIAL", call->wire_id, number)) {
                HDRVCALL call_handle = call->handle;
                call->tapi_handle = tapi_call;
                set_call_state(call, LINECALLSTATE_DIALING);
                *handle = call_handle;
                provider.completion(request, 0);
                call = find_call(call_handle);
                if (call)
                    notify_call_state(call);
                notify_call_count();
                refresh_features();
                result = (LONG)request;
            } else {
                ZeroMemory(call, sizeof(*call));
            }
        }
    }
    unlock_provider();
    return result;
}

static LONG check_feature(const Call *call, DWORD feature)
{
    if (!call || !call->tapi_handle)
        return LINEERR_INVALCALLHANDLE;
    return features(call) & feature ? 0 : (LONG)LINEERR_INVALCALLSTATE;
}

static LONG control_call(DRV_REQUESTID request, HDRVCALL handle, DWORD feature,
                         const char *verb, const char *arg)
{
    lock_provider();
    Call *call = find_call(handle);
    LONG result = check_feature(call, feature);
    if (!result)
        result = begin_request(feature == LINECALLFEATURE_BLINDTRANSFER ? TRANSFER : CONTROL,
                               request, verb, call, NULL, arg);
    unlock_provider();
    return result;
}

EXPORT TSPI_lineAnswer(DRV_REQUESTID request, HDRVCALL call, LPCSTR data, DWORD size)
{
    (void)data;
    if (size)
        return LINEERR_USERUSERINFOTOOBIG;
    return control_call(request, call, LINECALLFEATURE_ANSWER, "ANSWER", NULL);
}

EXPORT TSPI_lineHold(DRV_REQUESTID request, HDRVCALL call)
{
    return control_call(request, call, LINECALLFEATURE_HOLD, "HOLD", NULL);
}

EXPORT TSPI_lineUnhold(DRV_REQUESTID request, HDRVCALL handle)
{
    lock_provider();
    Call *call = find_call(handle);
    LONG result = check_feature(call, LINECALLFEATURE_UNHOLD);
    if (!result) {
        Call *peer = find_call(call->related);
        if (live(peer) && peer->consultation) {
            /* Unholding the original cancels its pending transfer. Stop the
             * consultation first so RESUME never competes for the headset. */
            if (peer->state != LINECALLSTATE_DIALTONE &&
                !send_command(0, "DROP", peer->wire_id, NULL)) {
                result = LINEERR_RESOURCEUNAVAIL;
            } else {
                Pending pending = { CANCEL_CONSULT, 0, request, handle, peer->handle, GetTickCount64() };
                provider.pending = pending;
                peer->dropping = TRUE;
                if (peer->state == LINECALLSTATE_DIALTONE)
                    end_call(peer);
                result = (LONG)request;
            }
        } else {
            result = begin_request(CONTROL, request, "RESUME", call, NULL, NULL);
        }
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineSwapHold(DRV_REQUESTID request, HDRVCALL active_handle, HDRVCALL held_handle)
{
    lock_provider();
    Call *active = find_call(active_handle);
    Call *target = find_call(held_handle);
    LONG result = check_feature(active, LINECALLFEATURE_SWAPHOLD);
    if (!target || !target->tapi_handle)
        result = LINEERR_INVALCALLHANDLE;
    else if (!result && (active->state != LINECALLSTATE_CONNECTED || !held(target)))
        result = LINEERR_INVALCALLSTATE;
    if (!result)
        result = begin_request(CONTROL, request, "SWAP", target, active, NULL);
    unlock_provider();
    return result;
}

EXPORT TSPI_lineBlindTransfer(DRV_REQUESTID request, HDRVCALL call, LPCWSTR destination, DWORD country)
{
    (void)country;
    char number[MAX_FRAME];
    if (!normalize_number(destination, number))
        return LINEERR_INVALADDRESS;
    return control_call(request, call, LINECALLFEATURE_BLINDTRANSFER, "BLIND", number);
}

static LONG setup_consultation(DRV_REQUESTID request, HDRVCALL handle, HTAPICALL tapi_consult,
                               LPHDRVCALL consult_handle, LPLINECALLPARAMS const params,
                               HTAPICALL tapi_parent, LPHDRVCALL parent_handle)
{
    if (!tapi_consult || !consult_handle)
        return LINEERR_INVALCONSULTCALLHANDLE;
    LONG result = validate_params(params);
    if (result)
        return result;
    lock_provider();
    Call *call = find_call(handle);
    result = check_feature(call, tapi_parent ? LINECALLFEATURE_SETUPCONF :
                                              LINECALLFEATURE_SETUPTRANSFER);
    if (!result) {
        Call *consult = new_call(outbound_id(), "");
        Call *parent = tapi_parent ? new_call(CONF_ID, "") : NULL;
        if (!consult || (tapi_parent && !parent)) {
            result = LINEERR_RESOURCEUNAVAIL;
        } else {
            consult->tapi_handle = tapi_consult;
            *consult_handle = consult->handle;
            if (parent) {
                parent->tapi_handle = tapi_parent;
                *parent_handle = parent->handle;
            }
            result = begin_request(parent ? SETUP_CONF : SETUP, request, "HOLD",
                                   call, consult, NULL);
        }
        if (result < 0) {
            if (consult)
                ZeroMemory(consult, sizeof(*consult));
            if (parent)
                ZeroMemory(parent, sizeof(*parent));
        }
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineSetupTransfer(DRV_REQUESTID request, HDRVCALL handle, HTAPICALL tapi_consult,
                              LPHDRVCALL consult_handle, LPLINECALLPARAMS const params)
{
    return setup_consultation(request, handle, tapi_consult, consult_handle, params, NULL, NULL);
}

EXPORT TSPI_lineSetupConference(DRV_REQUESTID request, HDRVCALL handle, HDRVLINE line,
                                HTAPICALL tapi_parent, LPHDRVCALL parent_handle,
                                HTAPICALL tapi_consult, LPHDRVCALL consult_handle,
                                DWORD parties, LPLINECALLPARAMS const params)
{
    (void)line; /* This provider requires an existing call. */
    if (!handle)
        return LINEERR_INVALCALLHANDLE;
    if (!tapi_parent || !parent_handle || parent_handle == consult_handle)
        return LINEERR_INVALCONFCALLHANDLE;
    if (parties > PARTIES)
        return LINEERR_CONFERENCEFULL;
    return setup_consultation(request, handle, tapi_consult, consult_handle, params,
                              tapi_parent, parent_handle);
}

static LONG two_party_request(Operation op, DRV_REQUESTID request, Call *call, Call *consult)
{
    char id[16];
    snprintf(id, sizeof(id), "%lu", (unsigned long)consult->wire_id);
    return begin_request(op, request, op == TRANSFER ? "COMPLETE" : "CONFERENCE",
                         call, consult, id);
}

EXPORT TSPI_lineAddToConference(DRV_REQUESTID request, HDRVCALL parent_handle,
                                HDRVCALL consult_handle)
{
    lock_provider();
    Call *parent = find_call(parent_handle);
    Call *consult = find_call(consult_handle);
    LONG result = LINEERR_INVALCONFCALLHANDLE;
    if (parent && parent == conference_parent()) {
        result = check_feature(parent, LINECALLFEATURE_ADDTOCONF);
        if (!consult || !consult->tapi_handle || parent->related != consult_handle)
            result = LINEERR_INVALCONSULTCALLHANDLE;
        if (!result) {
            Call *original = find_call(consult->related);
            if (!live(original) || original->dropping || original->state != LINECALLSTATE_CONFERENCED)
                result = LINEERR_INVALCALLSTATE;
            else
                result = two_party_request(ADD_CONF, request, original, consult);
        }
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineRemoveFromConference(DRV_REQUESTID request, HDRVCALL handle)
{
    lock_provider();
    Call *member = find_call(handle);
    LONG result = check_feature(member, LINECALLFEATURE_REMOVEFROMCONF);
    if (!result)
        result = begin_request(SPLIT_CONF, request, "SPLIT", member, other_call(member), NULL);
    unlock_provider();
    return result;
}

EXPORT TSPI_lineDial(DRV_REQUESTID request, HDRVCALL handle, LPCWSTR destination, DWORD country)
{
    (void)country;
    char number[MAX_FRAME];
    if (!normalize_number(destination, number))
        return LINEERR_INVALADDRESS;
    lock_provider();
    Call *call = find_call(handle);
    LONG result = check_feature(call, LINECALLFEATURE_DIAL);
    if (!result) {
        if (send_command(0, "DIAL", call->wire_id, number)) {
            memcpy(call->number, number, strlen(number) + 1);
            set_call_state(call, LINECALLSTATE_DIALING);
            provider.completion(request, 0);
            call = find_call(handle);
            if (live(call))
                notify_call_state(call);
            call_info(find_call(handle), LINECALLINFOSTATE_CALLEDID);
            refresh_features();
            result = (LONG)request;
        } else {
            result = LINEERR_RESOURCEUNAVAIL;
        }
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineCompleteTransfer(DRV_REQUESTID request, HDRVCALL handle, HDRVCALL consult_handle,
                                 HTAPICALL conference, LPHDRVCALL conference_handle, DWORD mode)
{
    if (mode != LINETRANSFERMODE_TRANSFER && mode != LINETRANSFERMODE_CONFERENCE)
        return LINEERR_INVALTRANSFERMODE;
    if (mode == LINETRANSFERMODE_CONFERENCE && (!conference || !conference_handle))
        return LINEERR_INVALCONFCALLHANDLE;
    lock_provider();
    Call *call = find_call(handle);
    Call *consult = find_call(consult_handle);
    LONG result = check_feature(call, LINECALLFEATURE_COMPLETETRANSF);
    if (!consult || !consult->tapi_handle)
        result = LINEERR_INVALCALLHANDLE;
    else if (!result && (call == consult || other_call(call) != consult ||
                         call->consultation || (call->related && call->related != consult_handle)))
        result = LINEERR_INVALCALLSTATE;
    if (!result && mode == LINETRANSFERMODE_CONFERENCE) {
        Call *parent = new_call(CONF_ID, "");
        if (!parent) {
            result = LINEERR_RESOURCEUNAVAIL;
        } else {
            parent->tapi_handle = conference;
            *conference_handle = parent->handle;
            result = two_party_request(MERGE_CONF, request, call, consult);
            if (result < 0)
                ZeroMemory(parent, sizeof(*parent));
        }
    } else if (!result) {
        result = two_party_request(TRANSFER, request, call, consult);
    }
    unlock_provider();
    return result;
}

EXPORT TSPI_lineDrop(DRV_REQUESTID request, HDRVCALL handle, LPCSTR data, DWORD size)
{
    (void)data;
    if (size)
        return LINEERR_USERUSERINFOTOOBIG;
    lock_provider();
    Call *call = find_call(handle);
    LONG result = check_feature(call, LINECALLFEATURE_DROP);
    if (!result && call->wire_id == CONF_ID) {
        result = drop_conference(call, request);
    } else if (!result) {
        BOOL local = call->state == LINECALLSTATE_DIALTONE;
        if (local || send_command(0, "DROP", call->wire_id, NULL)) {
            call->dropping = TRUE;
            call->drop_request = request;
            call->drop_started = GetTickCount64();
            if (local)
                end_call(call);
            else
                refresh_features();
            result = (LONG)request;
        } else {
            result = LINEERR_RESOURCEUNAVAIL;
        }
    }
    unlock_provider();
    return result;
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
        caps->dwMaxNumActiveCalls = PARTIES;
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
        caps->dwCallInfoStates = LINECALLINFOSTATE_CALLERID | LINECALLINFOSTATE_APPSPECIFIC |
                                 LINECALLINFOSTATE_CALLEDID | LINECALLINFOSTATE_RELATEDCALLID;
        caps->dwCallerIDFlags = LINECALLPARTYID_ADDRESS | LINECALLPARTYID_UNAVAIL;
        caps->dwCalledIDFlags = LINECALLPARTYID_ADDRESS | LINECALLPARTYID_UNAVAIL;
        caps->dwCallStates = CALL_STATES;
        caps->dwDisconnectModes = LINEDISCONNECTMODE_UNKNOWN | LINEDISCONNECTMODE_UNAVAIL;
        caps->dwMaxNumActiveCalls = PARTIES;
        caps->dwAddrCapFlags = LINEADDRCAPFLAGS_DIALED | LINEADDRCAPFLAGS_AUTORECONNECT |
                               LINEADDRCAPFLAGS_CONFDROP;
        caps->dwMaxNumConference = caps->dwMaxNumTransConf = PARTIES;
        caps->dwRemoveFromConfCaps = LINEREMOVEFROMCONF_ANY;
        caps->dwRemoveFromConfState = LINECALLSTATE_ONHOLD;
        caps->dwMaxNumOnHoldCalls = CALL_LIMIT;
        caps->dwMaxNumOnHoldPendingCalls = 1;
        caps->dwDialToneModes = LINEDIALTONEMODE_NORMAL;
        caps->dwTransferModes = LINETRANSFERMODE_TRANSFER | LINETRANSFERMODE_CONFERENCE;
        caps->dwCallFeatures = CALL_FEATURES;
        caps->dwCallFeatures2 = TRANSFER_FEATURES;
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
        Counts current = counts();
        status->dwNumActiveCalls = current.active;
        status->dwNumOnHoldCalls = current.held;
        status->dwNumOnHoldPendCalls = current.pending;
        status->dwNumInUse = (current.active || current.held || current.pending) ? 1 : 0;
        if (can_dial())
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
        Counts current = counts();
        status->dwNumActiveCalls = current.active;
        status->dwNumOnHoldCalls = current.held;
        status->dwNumOnHoldPendCalls = current.pending;
        if (provider.ready) {
            status->dwDevStatusFlags = LINEDEVSTATUSFLAGS_CONNECTED | LINEDEVSTATUSFLAGS_INSERVICE;
            status->dwAvailableMediaModes = LINEMEDIAMODE_INTERACTIVEVOICE;
            if (can_dial())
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
        Call *peer = call->state == LINECALLSTATE_CONFERENCED ?
                     conference_parent() : find_call(call->related);
        info->dwRelatedCallID = peer ? peer->wire_id : 0;
        info->dwOrigin = call->wire_id == CONF_ID ? LINECALLORIGIN_CONFERENCE :
                         (inbound ? LINECALLORIGIN_INBOUND : LINECALLORIGIN_OUTBOUND);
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
        status->dwCallStateMode = state_mode(call);
        status->dwCallFeatures = features(call);
        status->dwCallFeatures2 = (status->dwCallFeatures & LINECALLFEATURE_COMPLETETRANSF)
                                      ? TRANSFER_FEATURES : 0;
        status->tStateEntryTime = call->entered;
        status->dwDevSpecificSize = 0;
        status->dwDevSpecificOffset = 0;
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

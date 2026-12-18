/* Offline TSPI contract test. The test DLL uses a dedicated pipe. Neither
 * TAPISRV, a SIP account, an audio device nor a real destination is needed. */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <tapi.h>
#include <tspi.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define VERSION 0x00020000u
#define CHECK(condition) do { if (!(condition)) { \
    fprintf(stderr, "line %d: %s failed (Win32 %lu)\n", __LINE__, #condition, GetLastError()); \
    exit(1); } } while (0)
#define WAIT(condition) do { ULONGLONG until = GetTickCount64() + 4000; \
    while (!(condition)) { CHECK(GetTickCount64() < until); Sleep(5); } } while (0)

static HANDLE pipe;
static HDRVLINE line;
static PVOID volatile incoming;
static volatile LONG replies[64];
static volatile LONG results[64];
static volatile LONG setup_id;

static void CALLBACK completed(DRV_REQUESTID id, LONG result)
{
    CHECK(id && id < ARRAYSIZE(replies));
    InterlockedExchange(&results[id], result);
    CHECK(InterlockedIncrement(&replies[id]) == 1);
}

static void CALLBACK event(HTAPILINE device, HTAPICALL call, DWORD msg,
                           DWORD_PTR first, DWORD_PTR second, DWORD_PTR third)
{
    (void)device;
    (void)third;
    if (msg == LINE_NEWCALL) {
        *(HTAPICALL *)second = (HTAPICALL)2;
        InterlockedExchangePointer(&incoming, (PVOID)first);
    }
    /* A consultation handle must not escape before setup succeeds. */
    if (call == (HTAPICALL)3 && msg == LINE_CALLSTATE) {
        LONG id = InterlockedCompareExchange(&setup_id, 0, 0);
        CHECK(id && replies[id] && !results[id]);
    }
}

static void reply(DWORD id, LONG expected)
{
    WAIT(InterlockedCompareExchange(&replies[id], 0, 0) == 1);
    CHECK(results[id] == expected);
}

static void emit(const char *text)
{
    DWORD written;
    CHECK(WriteFile(pipe, text, (DWORD)strlen(text), &written, NULL) && written == strlen(text));
}

static DWORD available(void)
{
    DWORD size;
    CHECK(PeekNamedPipe(pipe, NULL, 0, NULL, &size, NULL));
    return size;
}

static void expect(const char *text)
{
    char bytes[256] = {0};
    DWORD size = (DWORD)strlen(text), read;
    CHECK(size < sizeof(bytes));
    WAIT(available() >= size);
    CHECK(ReadFile(pipe, bytes, size, &read, NULL) && read == size);
    if (strcmp(bytes, text))
        fprintf(stderr, "expected %sreceived %s\n", text, bytes);
    CHECK(!strcmp(bytes, text));
}

static LINECALLSTATUS status(HDRVCALL call)
{
    LINECALLSTATUS result = {0};
    result.dwTotalSize = sizeof(result);
    CHECK(!TSPI_lineGetCallStatus(call, &result));
    return result;
}

static LINEDEVSTATUS line_status(void)
{
    LINEDEVSTATUS result = {0};
    result.dwTotalSize = sizeof(result);
    CHECK(!TSPI_lineGetLineDevStatus(line, &result));
    return result;
}

static void counts(DWORD active, DWORD held, DWORD pending, BOOL can_dial)
{
    LINEADDRESSSTATUS address = {0};
    address.dwTotalSize = sizeof(address);
    CHECK(!TSPI_lineGetAddressStatus(line, 0, &address));
    LINEDEVSTATUS device = line_status();
    CHECK(device.dwNumActiveCalls == active && address.dwNumActiveCalls == active);
    CHECK(device.dwNumOnHoldCalls == held && address.dwNumOnHoldCalls == held);
    CHECK(device.dwNumOnHoldPendCalls == pending && address.dwNumOnHoldPendCalls == pending);
    CHECK(!!(device.dwLineFeatures & LINEFEATURE_MAKECALL) == can_dial);
    CHECK(!!(address.dwAddressFeatures & LINEADDRFEATURE_MAKECALL) == can_dial);
}

static void create_pipe(void)
{
    const WCHAR name[] = L"\\\\.\\pipe\\Streetblock.SipTapi.test";
    pipe = CreateNamedPipeW(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                            PIPE_TYPE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                            1, 4096, 4096, 0, NULL);
    CHECK(pipe != INVALID_HANDLE_VALUE);
}

static void open_provider(void)
{
    create_pipe();
    DWORD options;
    CHECK(!TSPI_providerInit(VERSION, 42, 1, 0, 1, 0, completed, &options));
    CHECK(!TSPI_lineOpen(1, (HTAPILINE)1, &line, VERSION, event));
    WAIT(ConnectNamedPipe(pipe, NULL) || GetLastError() == ERROR_PIPE_CONNECTED);
    CHECK(!(line_status().dwDevStatusFlags & LINEDEVSTATUSFLAGS_CONNECTED));
    emit("READY\n");
    WAIT(line_status().dwDevStatusFlags & LINEDEVSTATUSFLAGS_CONNECTED);
    LINEADDRESSCAPS caps = {0};
    caps.dwTotalSize = sizeof(caps);
    CHECK(!TSPI_lineGetAddressCaps(1, 0, VERSION, 0, &caps));
    CHECK(caps.dwMaxNumActiveCalls == 2 && caps.dwMaxNumOnHoldPendingCalls == 1);
    CHECK(caps.dwTransferModes == LINETRANSFERMODE_TRANSFER);
    DWORD expected = LINECALLFEATURE_HOLD | LINECALLFEATURE_UNHOLD | LINECALLFEATURE_SWAPHOLD |
        LINECALLFEATURE_BLINDTRANSFER | LINECALLFEATURE_SETUPTRANSFER | LINECALLFEATURE_COMPLETETRANSF;
    CHECK((caps.dwCallFeatures & expected) == expected);
    counts(0, 0, 0, TRUE);
}

int main(void)
{
    open_provider();
    HDRVCALL a, b;
    CHECK(TSPI_lineMakeCall(1, line, (HTAPICALL)1, &a, L"+49 (123) 456", 0, NULL) == 1);
    expect("DIAL\t1\t+49123456\n");
    reply(1, 0);
    CHECK(TSPI_lineHold(2, a) == (LONG)LINEERR_INVALCALLSTATE);
    emit("EVENT\t1\tCONNE");
    emit("CTED\t+49123456\n");
    WAIT(status(a).dwCallState == LINECALLSTATE_CONNECTED);
    CHECK(TSPI_lineHold(2, a) == 2);
    expect("REQ\t1\tHOLD\t1\n");
    CHECK(TSPI_lineHold(3, a) == (LONG)LINEERR_INVALCALLSTATE);
    emit("RESULT\t999\tOK\nRESULT\t1\tERROR\n");
    reply(2, (LONG)LINEERR_OPERATIONFAILED);
    CHECK(status(a).dwCallFeatures & LINECALLFEATURE_HOLD);
    CHECK(TSPI_lineHold(3, a) == 3);
    expect("REQ\t2\tHOLD\t1\n");
    emit("RESULT\t1\tOK\nEVENT\t1\tHELD\t\n");
    WAIT(status(a).dwCallState == LINECALLSTATE_ONHOLD);
    CHECK(!replies[3]);
    emit("RESULT\t2\tOK\n");
    reply(3, 0);
    counts(0, 1, 0, TRUE);
    CHECK(TSPI_lineUnhold(4, a) == 4);
    expect("REQ\t3\tRESUME\t1\n");
    emit("EVENT\t1\tCONNECTED\t\nRESULT\t3\tOK\n");
    reply(4, 0);
    counts(1, 0, 0, TRUE);
    puts("PASS hold, retry, late result and resume");

    emit("EVENT\t2147483648\tOFFERING\t222\n");
    WAIT(InterlockedCompareExchangePointer(&incoming, NULL, NULL));
    b = (HDRVCALL)incoming;
    CHECK(status(b).dwCallFeatures & LINECALLFEATURE_ANSWER);
    counts(2, 0, 0, FALSE);
    HDRVCALL third;
    CHECK(TSPI_lineMakeCall(5, line, (HTAPICALL)4, &third, L"333", 0, NULL) == (LONG)LINEERR_INUSE);
    CHECK(TSPI_lineAnswer(5, b, NULL, 0) == 5);
    expect("REQ\t4\tANSWER\t2147483648\n");
    emit("EVENT\t1\tHELD\t\nEVENT\t2147483648\tCONNECTED\t\nRESULT\t4\tOK\n");
    reply(5, 0);
    counts(1, 1, 0, FALSE);
    CHECK(TSPI_lineSwapHold(6, a, b) == (LONG)LINEERR_INVALCALLSTATE);
    CHECK(TSPI_lineSwapHold(6, b, a) == 6);
    expect("REQ\t5\tSWAP\t1\n");
    emit("EVENT\t2147483648\tHELD\t\nEVENT\t1\tCONNECTED\t\nRESULT\t5\tOK\n");
    reply(6, 0);
    CHECK(status(a).dwCallState == LINECALLSTATE_CONNECTED);
    CHECK(status(b).dwCallState == LINECALLSTATE_ONHOLD);
    CHECK(TSPI_lineDrop(7, b, NULL, 0) == 7);
    expect("DROP\t2147483648\n");
    CHECK(!replies[7]);
    emit("EVENT\t2147483648\tDISCONNECTED\t\n");
    WAIT(status(b).dwCallState == LINECALLSTATE_IDLE);
    reply(7, 0);
    CHECK(!TSPI_lineCloseCall(b));
    CHECK(TSPI_lineHold(8, b) == (LONG)LINEERR_INVALCALLHANDLE);
    puts("PASS waiting call, two-call limit, swap and handle retirement");

    CHECK(TSPI_lineBlindTransfer(8, a, L"12\t345", 0) == (LONG)LINEERR_INVALADDRESS);
    CHECK(TSPI_lineBlindTransfer(8, a, L"3-33", 0) == 8);
    expect("REQ\t6\tBLIND\t1\t333\n");
    emit("RESULT\t6\tERROR\n");
    reply(8, (LONG)LINEERR_OPERATIONFAILED);
    CHECK(status(a).dwCallState == LINECALLSTATE_CONNECTED);
    InterlockedExchange(&setup_id, 9);
    CHECK(TSPI_lineSetupTransfer(9, a, (HTAPICALL)3, &b, NULL) == 9);
    expect("REQ\t7\tHOLD\t1\n");
    counts(1, 0, 0, FALSE);
    emit("RESULT\t7\tERROR\n");
    reply(9, (LONG)LINEERR_OPERATIONFAILED);
    CHECK(TSPI_lineCloseCall(b) == (LONG)LINEERR_INVALCALLHANDLE);
    counts(1, 0, 0, TRUE);
    InterlockedExchange(&setup_id, 10);
    CHECK(TSPI_lineSetupTransfer(10, a, (HTAPICALL)3, &b, NULL) == 10);
    expect("REQ\t8\tHOLD\t1\n");
    emit("EVENT\t1\tHELD\t\nRESULT\t8\tOK\n");
    reply(10, 0);
    counts(1, 0, 1, FALSE);
    CHECK(status(b).dwCallFeatures & LINECALLFEATURE_DIAL);
    emit("EVENT\t2147483649\tOFFERING\t444\n");
    expect("DROP\t2147483649\n");
    CHECK(TSPI_lineDrop(11, b, NULL, 0) == 11);
    expect("REQ\t9\tRESUME\t1\n");
    emit("EVENT\t1\tCONNECTED\t\nRESULT\t9\tOK\n");
    WAIT(status(a).dwCallFeatures & LINECALLFEATURE_SETUPTRANSFER);
    CHECK(!TSPI_lineCloseCall(b));
    puts("PASS rejected transfers and cancellation before dialing");

    InterlockedExchange(&setup_id, 12);
    CHECK(TSPI_lineSetupTransfer(12, a, (HTAPICALL)3, &b, NULL) == 12);
    expect("REQ\t10\tHOLD\t1\n");
    emit("EVENT\t1\tHELD\t\nRESULT\t10\tOK\n");
    reply(12, 0);
    CHECK(TSPI_lineDial(13, b, L"444", 0) == 13);
    expect("DIAL\t4\t444\n");
    emit("EVENT\t4\tCONNECTED\t444\n");
    WAIT(status(a).dwCallFeatures & LINECALLFEATURE_COMPLETETRANSF);
    CHECK(TSPI_lineUnhold(14, a) == 14);
    expect("DROP\t4\n");
    emit("EVENT\t4\tDISCONNECTED\t\n");
    expect("REQ\t11\tRESUME\t1\n");
    emit("EVENT\t1\tCONNECTED\t\nRESULT\t11\tOK\n");
    reply(14, 0);
    CHECK(!TSPI_lineCloseCall(b));
    counts(1, 0, 0, TRUE);
    puts("PASS unhold cancels a connected consultation");

    InterlockedExchange(&setup_id, 15);
    CHECK(TSPI_lineSetupTransfer(15, a, (HTAPICALL)3, &b, NULL) == 15);
    expect("REQ\t12\tHOLD\t1\n");
    emit("EVENT\t1\tHELD\t\nRESULT\t12\tOK\n");
    reply(15, 0);
    CHECK(TSPI_lineDial(16, b, L"555", 0) == 16);
    expect("DIAL\t5\t555\n");
    emit("EVENT\t5\tCONNECTED\t555\n");
    WAIT(status(a).dwCallFeatures & LINECALLFEATURE_COMPLETETRANSF);
    LINECALLINFO info = {0};
    info.dwTotalSize = sizeof(info);
    CHECK(!TSPI_lineGetCallInfo(a, &info) && info.dwRelatedCallID == 5);
    CHECK(TSPI_lineCompleteTransfer(17, a, b, NULL, NULL, LINETRANSFERMODE_CONFERENCE) ==
          (LONG)LINEERR_INVALTRANSFERMODE);
    CHECK(TSPI_lineCompleteTransfer(17, a, b, NULL, NULL, LINETRANSFERMODE_TRANSFER) == 17);
    expect("REQ\t13\tCOMPLETE\t1\t5\n");
    emit("RESULT\t13\tERROR\n");
    reply(17, (LONG)LINEERR_OPERATIONFAILED);
    counts(1, 0, 1, FALSE);
    CHECK(TSPI_lineCompleteTransfer(18, a, b, NULL, NULL, LINETRANSFERMODE_TRANSFER) == 18);
    expect("REQ\t14\tCOMPLETE\t1\t5\n");
    emit("EVENT\t5\tDISCONNECTED\t\n");
    WAIT(status(b).dwCallFeatures == 0);
    CHECK(status(b).dwCallState != LINECALLSTATE_IDLE && !replies[18]);
    emit("RESULT\t14\tOK\nEVENT\t1\tDISCONNECTED\t\n");
    reply(18, 0);
    WAIT(status(a).dwCallState == LINECALLSTATE_IDLE);
    CHECK(!available());
    CHECK(!TSPI_lineCloseCall(a) && !TSPI_lineCloseCall(b));
    puts("PASS attended transfer, retry, BYE before result and no conference");

    CHECK(TSPI_lineMakeCall(19, line, (HTAPICALL)1, &a, L"666", 0, NULL) == 19);
    expect("DIAL\t6\t666\n");
    emit("EVENT\t6\tCONNECTED\t\n");
    WAIT(status(a).dwCallState == LINECALLSTATE_CONNECTED);
    CHECK(TSPI_lineBlindTransfer(20, a, L"777", 0) == 20);
    expect("REQ\t15\tBLIND\t6\t777\n");
    emit("RESULT\t15\tOK\nEVENT\t6\tDISCONNECTED\t\n");
    reply(20, 0);
    WAIT(status(a).dwCallState == LINECALLSTATE_IDLE);
    CHECK(!TSPI_lineCloseCall(a));
    CHECK(TSPI_lineMakeCall(21, line, (HTAPICALL)1, &a, L"888", 0, NULL) == 21);
    expect("DIAL\t7\t888\n");
    emit("EVENT\t7\tCONNECTED\t\n");
    WAIT(status(a).dwCallState == LINECALLSTATE_CONNECTED);
    CHECK(TSPI_lineHold(22, a) == 22);
    expect("REQ\t16\tHOLD\t7\n");
    CloseHandle(pipe);
    reply(22, (LONG)LINEERR_OPERATIONFAILED);
    WAIT(status(a).dwCallState == LINECALLSTATE_IDLE);
    CHECK(!TSPI_lineCloseCall(a));
    puts("PASS blind transfer and pipe loss during hold");

    InterlockedExchangePointer(&incoming, NULL);
    create_pipe();
    WAIT(ConnectNamedPipe(pipe, NULL) || GetLastError() == ERROR_PIPE_CONNECTED);
    emit("EVENT\t8\tHELD\t888\n");
    WAIT(InterlockedCompareExchangePointer(&incoming, NULL, NULL));
    a = (HDRVCALL)incoming;
    CHECK(status(a).dwCallState == LINECALLSTATE_ONHOLD);
    CHECK(TSPI_lineMakeCall(23, line, (HTAPICALL)1, &b, L"999", 0, NULL) ==
          (LONG)LINEERR_RESOURCEUNAVAIL);
    emit("READY\n");
    WAIT(line_status().dwDevStatusFlags & LINEDEVSTATUSFLAGS_CONNECTED);
    counts(0, 1, 0, TRUE);
    CHECK(TSPI_lineMakeCall(23, line, (HTAPICALL)1, &b, L"999", 0, NULL) == 23);
    /* The next ID after 7 was already present in the authoritative snapshot. */
    expect("DIAL\t9\t999\n");
    emit("EVENT\t9\tCONNECTED\t999\n");
    WAIT(status(b).dwCallFeatures & LINECALLFEATURE_SWAPHOLD);
    CHECK(!TSPI_lineCloseCall(a));
    expect("DROP\t8\n");
    CHECK(TSPI_lineHold(24, a) == (LONG)LINEERR_INVALCALLHANDLE);
    emit("EVENT\t8\tDISCONNECTED\t888\n");
    WAIT(status(b).dwCallFeatures & LINECALLFEATURE_SETUPTRANSFER);
    puts("PASS resume from snapshot, ID collision avoidance and close-drop");

    InterlockedExchange(&setup_id, 24);
    CHECK(TSPI_lineSetupTransfer(24, b, (HTAPICALL)4, &a, NULL) == 24);
    expect("REQ\t17\tHOLD\t9\n");
    emit("EVENT\t9\tHELD\t999\nRESULT\t17\tOK\n");
    reply(24, 0);
    CHECK(TSPI_lineDial(25, a, L"111", 0) == 25);
    expect("DIAL\t10\t111\n");
    emit("EVENT\t10\tCONNECTED\t111\nEVENT\t9\tDISCONNECTED\t999\n");
    WAIT(status(a).dwCallFeatures & LINECALLFEATURE_SETUPTRANSFER);
    CHECK(!TSPI_lineCloseCall(b));
    InterlockedExchange(&setup_id, 26);
    CHECK(TSPI_lineSetupTransfer(26, a, (HTAPICALL)3, &b, NULL) == 26);
    expect("REQ\t18\tHOLD\t10\n");
    emit("EVENT\t10\tHELD\t111\nRESULT\t18\tOK\n");
    reply(26, 0);
    CHECK(TSPI_lineDial(27, b, L"222", 0) == 27);
    expect("DIAL\t11\t222\n");
    emit("EVENT\t11\tCONNECTED\t222\n");
    WAIT(status(a).dwCallFeatures & LINECALLFEATURE_COMPLETETRANSF);
    CHECK(!(status(b).dwCallFeatures & LINECALLFEATURE_COMPLETETRANSF));
    CHECK(TSPI_lineSwapHold(28, b, a) == 28);
    expect("REQ\t19\tSWAP\t10\n");
    emit("EVENT\t11\tDISCONNECTED\t222\nRESULT\t19\tERROR\n");
    reply(28, (LONG)LINEERR_OPERATIONFAILED);
    expect("REQ\t20\tRESUME\t10\n");
    emit("EVENT\t10\tCONNECTED\t111\nRESULT\t20\tOK\n");
    WAIT(status(a).dwCallFeatures & LINECALLFEATURE_SETUPTRANSFER);
    CHECK(!TSPI_lineCloseCall(b));
    puts("PASS surviving consultation can transfer again and recover a failed swap");

    InterlockedExchange(&setup_id, 29);
    CHECK(TSPI_lineSetupTransfer(29, a, (HTAPICALL)3, &b, NULL) == 29);
    expect("REQ\t21\tHOLD\t10\n");
    CHECK(!TSPI_lineCloseCall(a));
    reply(29, (LONG)LINEERR_OPERATIONFAILED);
    expect("DROP\t10\n");
    CHECK(TSPI_lineCloseCall(b) == (LONG)LINEERR_INVALCALLHANDLE);
    emit("EVENT\t10\tHELD\t111\nRESULT\t21\tOK\nEVENT\t10\tDISCONNECTED\t111\n");
    WAIT(line_status().dwNumActiveCalls == 0 && line_status().dwNumOnHoldCalls == 0);
    counts(0, 0, 0, TRUE);
    puts("PASS handle closed during setup, no ghost consultation");

    InterlockedExchangePointer(&incoming, NULL);
    emit("EVENT\t2147483650\tOFFERING\t333\n");
    WAIT(InterlockedCompareExchangePointer(&incoming, NULL, NULL));
    a = (HDRVCALL)InterlockedExchangePointer(&incoming, NULL);
    emit("EVENT\t2147483651\tOFFERING\t444\n");
    WAIT(InterlockedCompareExchangePointer(&incoming, NULL, NULL));
    b = (HDRVCALL)incoming;
    CHECK(status(a).dwCallFeatures & LINECALLFEATURE_ANSWER);
    CHECK(status(b).dwCallFeatures & LINECALLFEATURE_ANSWER);
    CHECK(TSPI_lineAnswer(30, b, NULL, 0) == 30);
    expect("REQ\t22\tANSWER\t2147483651\n");
    emit("EVENT\t2147483651\tCONNECTED\t444\nRESULT\t22\tOK\n");
    reply(30, 0);
    CHECK(status(a).dwCallState == LINECALLSTATE_OFFERING);
    CHECK(status(b).dwCallState == LINECALLSTATE_CONNECTED);
    CHECK(TSPI_lineDrop(31, b, NULL, 0) == 31);
    expect("DROP\t2147483651\n");
    CloseHandle(pipe);
    reply(31, (LONG)LINEERR_OPERATIONFAILED);
    WAIT(status(b).dwCallState == LINECALLSTATE_IDLE);
    CHECK(!TSPI_lineClose(line));
    CHECK(!TSPI_providerShutdown(VERSION, 42));
    puts("PASS selecting either of two simultaneous offers and failed drop");
    return 0;
}

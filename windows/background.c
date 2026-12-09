#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <sddl.h>
#include <shellapi.h>
#include <stdio.h>
#include <wchar.h>

#define STOP_TIMEOUT_MS 40000
#define RETRY_SIP_EXIT_CODE 75 /* sip-tapi reports a temporary signaling error */
#define FIRST_RETRY_SECONDS 2
#define MAX_RETRY_SECONDS 60
#define STABLE_RUN_MS 120000
#define NAME_CAPACITY 160
#define PATH_CAPACITY 32768

static BOOL session_names(wchar_t *lock_name, wchar_t *stop_name)
{
    struct {
        TOKEN_USER user;
        BYTE sid[SECURITY_MAX_SID_SIZE];
    } identity;
    HANDLE token;
    DWORD size;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) {
        return FALSE;
    }
    BOOL found = GetTokenInformation(token, TokenUser, &identity, sizeof(identity), &size);
    CloseHandle(token);

    LPWSTR sid;
    if (!found || !ConvertSidToStringSidW(identity.user.User.Sid, &sid)) {
        return FALSE;
    }
    int lock_length = swprintf(lock_name, NAME_CAPACITY, L"Local\\Streetblock.SipTapi.Run.%ls", sid);
    int stop_length = swprintf(stop_name, NAME_CAPACITY, L"Local\\Streetblock.SipTapi.Stop.%ls", sid);
    LocalFree(sid);
    return lock_length > 0 && lock_length < NAME_CAPACITY
        && stop_length > 0 && stop_length < NAME_CAPACITY;
}

static BOOL client_paths(wchar_t *directory, wchar_t *client, wchar_t *log)
{
    DWORD length = GetModuleFileNameW(NULL, directory, PATH_CAPACITY);
    if (!length || length >= PATH_CAPACITY) {
        return FALSE;
    }
    wchar_t *name = wcsrchr(directory, L'\\');
    if (!name) {
        return FALSE;
    }
    name[1] = L'\0';
    int client_length = swprintf(client, PATH_CAPACITY, L"%lssip-tapi.exe", directory);
    int log_length = swprintf(log, PATH_CAPACITY, L"%lssip-tapi.log", directory);
    return client_length > 0 && client_length < PATH_CAPACITY
        && log_length > 0 && log_length < PATH_CAPACITY;
}

static const wchar_t *run_attempt(const wchar_t *directory, const wchar_t *client, HANDLE log,
                                  HANDLE stop, DWORD *code)
{
    SECURITY_ATTRIBUTES inherit = { sizeof(inherit), NULL, TRUE };
    HANDLE input, commands;
    if (!CreatePipe(&input, &commands, &inherit, 0)) {
        return L"Der Steuerkanal des SIP-Clients konnte nicht geöffnet werden.";
    }
    STARTUPINFOW start = { 0 };
    start.cb = sizeof(start);
    start.dwFlags = STARTF_USESTDHANDLES;
    start.hStdInput = input;
    start.hStdOutput = log;
    start.hStdError = log;
    PROCESS_INFORMATION process;
    wchar_t arguments[] = L"sip-tapi.exe --config config.local.json";
    BOOL started = SetHandleInformation(commands, HANDLE_FLAG_INHERIT, 0)
        && CreateProcessW(client, arguments, NULL, NULL, TRUE, CREATE_NO_WINDOW,
                          NULL, directory, &start, &process);
    CloseHandle(input);
    if (!started) {
        CloseHandle(commands);
        return L"sip-tapi.exe konnte nicht gestartet werden.";
    }
    CloseHandle(process.hThread);

    HANDLE wait_handles[] = { process.hProcess, stop };
    DWORD ready = WaitForMultipleObjects(ARRAYSIZE(wait_handles), wait_handles, FALSE, INFINITE);
    if (ready != WAIT_OBJECT_0) {
        const char quit[] = "quit\n";
        DWORD written;
        WriteFile(commands, quit, sizeof(quit) - 1, &written, NULL);
    }
    CloseHandle(commands);
    WaitForSingleObject(process.hProcess, INFINITE);
    BOOL exited = GetExitCodeProcess(process.hProcess, code);
    CloseHandle(process.hProcess);
    return exited ? NULL : L"Der Exitcode des SIP-Clients konnte nicht gelesen werden.";
}

static void log_retry(HANDLE log, unsigned seconds)
{
    SYSTEMTIME now;
    GetSystemTime(&now);
    char message[128];
    int length = snprintf(message, sizeof(message),
                          "[%04u-%02u-%02u %02u:%02u:%02u UTC] SIP reconnect in %u s.\r\n",
                          (unsigned)now.wYear, (unsigned)now.wMonth, (unsigned)now.wDay,
                          (unsigned)now.wHour, (unsigned)now.wMinute, (unsigned)now.wSecond,
                          seconds);
    if (length > 0 && length < (int)sizeof(message)) {
        DWORD written;
        WriteFile(log, message, (DWORD)length, &written, NULL);
    }
}

static const wchar_t *run_client(HANDLE stop)
{
    static wchar_t directory[PATH_CAPACITY], client[PATH_CAPACITY], log[PATH_CAPACITY];
    if (!client_paths(directory, client, log)) {
        return L"Der Ordner des SIP-Clients konnte nicht ermittelt werden.";
    }

    SECURITY_ATTRIBUTES inherit = { sizeof(inherit), NULL, TRUE };
    HANDLE output = CreateFileW(log, GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                                &inherit, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    if (output == INVALID_HANDLE_VALUE) {
        return L"Das Startprotokoll sip-tapi.log konnte nicht geöffnet werden.";
    }

    const wchar_t *error = NULL;
    unsigned delay = 0;
    unsigned retry_seconds = FIRST_RETRY_SECONDS;
    while (WaitForSingleObject(stop, delay) == WAIT_TIMEOUT) {
        ULONGLONG started = GetTickCount64();
        DWORD code;
        error = run_attempt(directory, client, output, stop, &code);
        if (error || code == 0 || WaitForSingleObject(stop, 0) == WAIT_OBJECT_0) {
            break;
        }
        if (code != RETRY_SIP_EXIT_CODE) {
            error = L"Der SIP-Client meldet einen Fehler. Details stehen in sip-tapi.log im Installationsordner.";
            break;
        }
        if (GetTickCount64() - started >= STABLE_RUN_MS) {
            retry_seconds = FIRST_RETRY_SECONDS;
        }
        log_retry(output, retry_seconds);
        delay = retry_seconds * 1000;
        retry_seconds = min(retry_seconds * 2, MAX_RETRY_SECONDS);
    }
    CloseHandle(output);
    return error;
}

static BOOL stop_client(HANDLE lock, HANDLE stop, DWORD lock_state)
{
    if (lock_state == WAIT_TIMEOUT && SetEvent(stop)) {
        lock_state = WaitForSingleObject(lock, STOP_TIMEOUT_MS);
    }
    if (lock_state == WAIT_OBJECT_0 || lock_state == WAIT_ABANDONED) {
        ReleaseMutex(lock);
        return TRUE;
    }
    return FALSE;
}

int WINAPI wWinMain(HINSTANCE instance, HINSTANCE previous, PWSTR arguments, int show)
{
    (void)instance;
    (void)previous;
    (void)arguments;
    (void)show;
    int count;
    LPWSTR *options = CommandLineToArgvW(GetCommandLineW(), &count);
    if (!options) {
        return 1;
    }
    BOOL stopping = count == 2 && wcscmp(options[1], L"--stop") == 0;
    LocalFree(options);
    const wchar_t *error = L"Streetblock SIP konnte den Hintergrundstart nicht vorbereiten.";
    wchar_t lock_name[NAME_CAPACITY], stop_name[NAME_CAPACITY];
    if (session_names(lock_name, stop_name)) {
        HANDLE lock = CreateMutexW(NULL, FALSE, lock_name);
        HANDLE stop = CreateEventW(NULL, FALSE, FALSE, stop_name);
        if (lock && stop) {
            DWORD lock_state = WaitForSingleObject(lock, 0);
            if (stopping) {
                error = stop_client(lock, stop, lock_state) ? NULL : error;
            } else if (lock_state == WAIT_OBJECT_0 || lock_state == WAIT_ABANDONED) {
                error = run_client(stop);
                ReleaseMutex(lock);
            } else if (lock_state == WAIT_TIMEOUT) {
                error = NULL;
            }
        }
        if (stop) {
            CloseHandle(stop);
        }
        if (lock) {
            CloseHandle(lock);
        }
    }
    if (error && !stopping) {
        MessageBoxW(NULL, error, L"Streetblock SIP", MB_OK | MB_ICONERROR);
    }
    return error ? 1 : 0;
}

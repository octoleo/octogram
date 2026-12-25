// Small offline stand-in for the TDLib JSON ABI. Only scripted calls are
// accepted. Unexpected calls (including unauthorized writes) fail the test.
#include <assert.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static char queue[8][1024], result[1024];
static unsigned head, tail;

// Each managed worker has its own TDLib client. Use its actual database
// directory, including any imported session subdirectory, for fixture state.
static char managed_root[512];

static void managed_parameters(const char *request) {
    const char field[] = "\"database_directory\":\"";
    const char *start = strstr(request, field);
    assert(start);
    start += sizeof field - 1;
    const char *end = strstr(start, "/db\"");
    assert(end && (size_t)(end - start) < sizeof managed_root);
    memcpy(managed_root, start, end - start);
    managed_root[end - start] = '\0';
    assert(strstr(managed_root, "/alice/") || strstr(managed_root, "/bob/"));
}

static int managed_flag(const char *name) {
    if (!*managed_root) return 0;
    char path[640];
    int n = snprintf(path, sizeof path, "%s/db/%s", managed_root, name);
    assert(n > 0 && (size_t)n < sizeof path);
    return access(path, F_OK) == 0;
}

static void emit(long id, const char *fields) {
    assert(tail - head < 8);
    char extra[64] = "";
    if (id) snprintf(extra, sizeof extra, ",\"@extra\":%ld", id);
    int n = snprintf(queue[tail++ % 8], sizeof result,
                     "{\"@client_id\":1,%s%s}", fields, extra);
    assert(n > 0 && (size_t)n < sizeof result);
}

#define STATE(name) emit(0, "\"@type\":\"updateAuthorizationState\"," \
                            "\"authorization_state\":{\"@type\":\"authorizationState" name "\"}")
#define CALL(name) strstr(request, "\"@type\":\"" name "\"")

int td_create_client_id(void) { return 1; }

const char *td_execute(const char *request) {
    assert(CALL("setLogVerbosityLevel") || CALL("setLogStream"));
    return "{\"@type\":\"ok\"}";
}

void td_send(int client, const char *request) {
    assert(client == 1);
    const char *mode = getenv("OCTOGRAM_FIXTURE");
    const char *extra = strstr(request, "\"@extra\":");
    long id = extra ? strtol(extra + 9, NULL, 10) : 0;
    pthread_mutex_lock(&lock);
    if (CALL("getOption")) {
        STATE("WaitTdlibParameters");
        emit(id, "\"@type\":\"optionValueString\",\"value\":\"fixture\"");
    } else if (CALL("close")) {
        STATE("Closing");
        STATE("Closed");
    } else if (CALL("setTdlibParameters")) {
        assert(strstr(request, "\"api_id\":12345,") && strstr(request, "\"database_encryption_key\":\""));
        assert(strstr(request, "\"use_secret_chats\":false"));
        if (!strcmp(mode, "managed")) managed_parameters(request);
        if (!strcmp(mode, "rejected")) {
            emit(id, "\"@type\":\"error\",\"code\":401,\"message\":\"private-error-details\"");
        } else {
            // An update can precede the reply to the request which caused it.
            if (!strcmp(mode, "login")) STATE("WaitPhoneNumber");
            else STATE("Ready");
            emit(id, "\"@type\":\"ok\"");
        }
    } else if (CALL("getMe")) {
        if (!strcmp(mode,"revoked") || managed_flag("revoked")) {
            STATE("LoggingOut");
            STATE("Closing");
            STATE("Closed");
        } else if (!strcmp(mode, "bot"))
            emit(id, "\"@type\":\"user\",\"id\":7,\"type\":{\"@type\":\"userTypeBot\"}");
        else if (!strcmp(mode, "second") || strstr(managed_root, "/bob/"))
            emit(id, "\"@type\":\"user\",\"id\":8,\"type\":{\"@type\":\"userTypeRegular\"}");
        else
            emit(id, "\"@type\":\"user\",\"id\":7,\"type\":{\"@type\":\"userTypeRegular\"},"
                     "\"phone_number\":\"private-number\"");
    } else if (CALL("createNewSupergroupChat")) {
        assert(strstr(request, "\"is_channel\":true") && strstr(request, "\"title\":\"News\""));
        emit(id, "\"@type\":\"chat\",\"id\":-1000000000007,\"title\":\"News\","
                 "\"type\":{\"@type\":\"chatTypeSupergroup\",\"supergroup_id\":7,\"is_channel\":true}");
    } else if (CALL("getActiveSessions")) {
        if (!strcmp(mode, "offline") || managed_flag("offline"))
            emit(id, "\"@type\":\"error\",\"code\":500,\"message\":\"private-error-details\"");
        else
            emit(id, "\"@type\":\"sessions\",\"sessions\":[{\"@type\":\"session\",\"is_current\":true}]");
    } else if (CALL("getCurrentState")) {
        emit(id, "\"@type\":\"updates\",\"updates\":[]");
    } else if (CALL("getChats")) {
        emit(id, CALL("chatListArchive") ? "\"@type\":\"chats\",\"chat_ids\":[314]"
                                        : "\"@type\":\"chats\",\"chat_ids\":[-42]");
    } else if (CALL("getChat")) {
        emit(id, strstr(request, "\"chat_id\":314")
            ? "\"@type\":\"chat\",\"id\":314,\"title\":\"DM\",\"type\":{\"@type\":\"chatTypePrivate\"}"
            : "\"@type\":\"chat\",\"id\":-42,\"title\":\"Feed\",\"type\":{\"@type\":\"chatTypeBasicGroup\"}");
    } else if (CALL("getChatHistory")) {
        assert(strstr(request, "\"chat_id\":-42,"));
        emit(id, "\"@type\":\"messages\",\"messages\":[{\"@type\":\"message\",\"id\":17,"
                 "\"chat_id\":-42,\"can_be_saved\":true,"
                 "\"sender_id\":{\"@type\":\"messageSenderUser\",\"user_id\":7},"
                 "\"content\":{\"@type\":\"messageText\",\"text\":{\"text\":\"hello\"}}}]");
    } else if (CALL("getUser")) {
        emit(id, "\"@type\":\"user\",\"id\":7,\"first_name\":\"Reader\",\"phone_number\":\"private-number\"");
    } else if (CALL("getMessage")) {
        assert(strstr(request, "\"chat_id\":-42,") && strstr(request, "\"message_id\":18"));
        emit(id, "\"@type\":\"message\",\"id\":18,\"chat_id\":-42,\"can_be_saved\":true,"
                 "\"content\":{\"@type\":\"messageAudio\",\"audio\":{\"mime_type\":\"audio/mpeg\","
                 "\"audio\":{\"id\":81,\"size\":1048576,\"remote\":{\"unique_id\":\"song\"}}}}");
    } else if (CALL("downloadFile")) {
        // Only the four requested bytes exist in the sparse cache.
        assert(strstr(request, "\"file_id\":81,") && strstr(request, "\"offset\":65536,"));
        assert(strstr(request, "\"limit\":4,") && strstr(request, "\"synchronous\":true"));
        char fields[768];
        int n = snprintf(fields, sizeof fields,
                         "\"@type\":\"file\",\"id\":81,\"size\":1048576,"
                         "\"local\":{\"path\":\"%s/files/partial\",\"is_downloading_completed\":false,"
                         "\"download_offset\":65536,\"downloaded_prefix_size\":4}",
                         *managed_root ? managed_root : getenv("OCTOGRAM_STATE_DIR"));
        assert(n > 0 && (size_t)n < sizeof fields);
        emit(id, fields);
    } else {
        abort();
    }
    pthread_mutex_unlock(&lock);
}

const char *td_receive(double timeout) {
    (void)timeout;
    pthread_mutex_lock(&lock);
    if (head != tail) {
        memcpy(result, queue[head++ % 8], sizeof result);
        pthread_mutex_unlock(&lock);
        return result;
    }
    pthread_mutex_unlock(&lock);
    usleep(1000);
    return NULL;
}

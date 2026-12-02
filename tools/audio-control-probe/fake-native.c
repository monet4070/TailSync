// Diagnostic-only adapter. Never package with TailSync: it records attempted
// native initialization and refuses to open any capture or playback device.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
typedef uint32_t (*Callback)(void *, float *, uint32_t);
static void attempted(int capture) {
    const char *path = getenv("TAILSYNC_AUDIO_FLOW_TEST_LOG");
    if (!path) return;
    FILE *file = fopen(path, "a");
    if (file) { fprintf(file, "{\"capture\":%s,\"opened\":false}\n", capture ? "true" : "false"); fclose(file); }
}
void *ts_audio_open(int capture, Callback callback, void *context) {
    (void)callback; (void)context; attempted(capture); return NULL;
}
void *ts_audio_open_output(const char *uid, Callback callback, void *context) {
    (void)uid; return ts_audio_open(0, callback, context);
}
void ts_audio_close(void *pointer) { (void)pointer; }
int32_t ts_audio_poll(void *pointer) { (void)pointer; return 0; }
double ts_audio_rate(void *pointer) { (void)pointer; return 48000; }

uint32_t ts_audio_abi_version(void) { return 2; }

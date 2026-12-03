// Offline lifecycle fixture only. Never package this as an audio adapter.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
typedef uint32_t (*Callback)(void *, float *, uint32_t);
static Callback callback;
static void *context;
void *ts_audio_open(int capture, Callback cb, void *ctx) {
    (void)capture; callback = cb; context = ctx; return &callback;
}
void ts_audio_close(void *pointer) {
    (void)pointer; callback = NULL;
    const char *path = getenv("TAILSYNC_AUDIO_NATIVE_FIXTURE");
    if (path) { FILE *file = fopen(path, "w"); if (file) { fputs("closed\n", file); fclose(file); } }
}
int32_t ts_audio_poll(void *pointer) {
    (void)pointer; float buffer[960] = {0};
    if (callback) callback(context, buffer, 960);
    return 0;
}
double ts_audio_rate(void *pointer) { (void)pointer; return 48000; }

uint32_t ts_audio_abi_version(void) { return 2; }

// Isolated integration fixture only. Synthetic PCM, no OS audio or permissions.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <math.h>
#include <time.h>
typedef uint32_t (*Callback)(void*,float*,uint32_t);
typedef struct { int capture;Callback callback;void *context;uint64_t previous,index,gap_start; } Stream;
static uint64_t micros(void){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return (uint64_t)t.tv_sec*1000000+t.tv_nsec/1000;}
#ifndef TS_AUDIO_ABI
#define TS_AUDIO_ABI 2
#endif
uint32_t ts_audio_abi_version(void){return TS_AUDIO_ABI;}
void *ts_audio_open(int capture,Callback callback,void *context){Stream*s=calloc(1,sizeof(Stream));s->capture=capture;s->callback=callback;s->context=context;if(capture&&getenv("TAILSYNC_AUDIO_FAKE_CAPTURE_GAP"))s->gap_start=micros()+1500000;return s;}
void *ts_audio_open_output(const char *uid,Callback callback,void *context){(void)uid;return ts_audio_open(0,callback,context);}
void ts_audio_close(void *p){free(p);}
double ts_audio_rate(void *p){(void)p;return 48000;}
int32_t ts_audio_poll(void *p){
    Stream*s=p;uint64_t now=micros();if(now-s->previous<10000)return 0;s->previous=s->previous?s->previous+10000:now;
    if(s->gap_start && now>=s->gap_start && now-s->gap_start<600000)return 0;
    uint32_t count=960;const char*spec=getenv("TAILSYNC_AUDIO_FAKE_CALLBACK_SAMPLES");if(!s->capture&&spec)count=(uint32_t)atoi(spec);if(count>8192)count=8192;
    float buffer[8192]={0};if(s->capture)for(uint32_t i=0;i<count/2;i++){float x=0.4f*sinf((float)(s->index+i)*220.f*6.283185307f/48000.f);buffer[i*2]=x;buffer[i*2+1]=-x;}s->index+=count/2;
    s->callback(s->context,buffer,count);
    if(!s->capture){const char*path=getenv("TAILSYNC_AUDIO_FAKE_RENDER_LOG");if(path){float peak=0;for(uint32_t i=0;i<count;i++)if(fabsf(buffer[i])>peak)peak=fabsf(buffer[i]);FILE*f=fopen(path,"a");if(f){fprintf(f,"{\"samples\":%u,\"peak\":%.9g}\n",count,peak);fclose(f);}}}
    return 0;
}

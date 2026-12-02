#include <opus/opus.h>
#include <stdio.h>
#include <math.h>
#include <stdlib.h>
#define CHECK_CTL(call) do { int status = (call); if (status != OPUS_OK) { \
 fprintf(stderr, "Opus control failed: %d\n", status); \
 opus_encoder_destroy(e); exit(2); } } while (0)
static void run(int bitrate,int fec,int loss){
 int err; OpusEncoder *e=opus_encoder_create(48000,2,OPUS_APPLICATION_AUDIO,&err);
 if(!e || err){printf("{\"error\":%d}",err);return;}
 CHECK_CTL(opus_encoder_ctl(e,OPUS_SET_BITRATE(bitrate))); CHECK_CTL(opus_encoder_ctl(e,OPUS_SET_VBR(1)));
 CHECK_CTL(opus_encoder_ctl(e,OPUS_SET_INBAND_FEC(fec)));CHECK_CTL(opus_encoder_ctl(e,OPUS_SET_PACKET_LOSS_PERC(loss)));
 int lookahead = 0; CHECK_CTL(opus_encoder_ctl(e,OPUS_GET_LOOKAHEAD(&lookahead)));
 int celt=0,silk=0,hybrid=0,min=99999,max=0,total=0; unsigned char packet[1060];float pcm[960];
 for(int k=0;k<400;k++){
  for(int i=0;i<480;i++){
   double t=(k*480.0+i)/48000.0;
   pcm[2*i]=(float)(.17*sin(2*M_PI*440*t)+.08*sin(2*M_PI*1234*t));
   pcm[2*i+1]=(float)(.17*sin(2*M_PI*660*t)+.08*sin(2*M_PI*2456*t));
  }
  int n=opus_encode_float(e,pcm,480,packet,1060);if(n<0){printf("{\"error\":%d}",n);opus_encoder_destroy(e);return;}
  if(packet[0]&0x80)celt++;else if((packet[0]&0x60)==0x60)hybrid++;else silk++;
  if(n<min)min=n;if(n>max)max=n;total+=n;
 }
 printf("{\"bitrate\":%d,\"fec\":%d,\"expected_loss_pct\":%d,\"lookahead_samples\":%d,\"packets\":400,\"celt\":%d,\"silk\":%d,\"hybrid\":%d,\"min_bytes\":%d,\"max_bytes\":%d,\"mean_bytes\":%.3f}",bitrate,fec,loss,lookahead,celt,silk,hybrid,min,max,total/400.0);
 opus_encoder_destroy(e);
}
int main(){printf("{\"library\":\"%s\",\"scope\":\"local debug-build static library; synthetic tones; no device or network\",\"cases\":[",opus_get_version_string());run(192000,0,0);printf(",");run(192000,1,10);printf(",");run(96000,1,10);printf("]}\n");return 0;}

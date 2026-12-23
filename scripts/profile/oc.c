// open/read/close/stat latency in TSC cycles. oc FILE CPU N [threads]
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <fcntl.h>
#include <unistd.h>
#include <sched.h>
#include <pthread.h>
#include <sys/stat.h>
#include <x86intrin.h>
static inline unsigned long t(void){unsigned a;_mm_lfence();unsigned long r=__rdtscp(&a);_mm_lfence();return r;}
static int cmp(const void*a,const void*b){unsigned long x=*(unsigned long*)a,y=*(unsigned long*)b;return x<y?-1:x>y;}
static const char*F;static int N;static double GHZ=3.250006;
static unsigned long *S[4];
static void st(const char*n,unsigned long*v,long c){qsort(v,c,8,cmp);double s=0;for(long i=0;i<c;i++)s+=v[i];
 printf("  %-6s mean %7.2f  p50 %7.2f  p90 %7.2f  p99 %7.2f us  (p50 %lu cycles)\n",n,s/c/GHZ/1e3,v[c/2]/GHZ/1e3,v[c*9/10]/GHZ/1e3,v[c*99/100]/GHZ/1e3,v[c/2]);}
struct a{int id,cpu;};
static void*w(void*p){struct a*a=p;if(a->cpu>=0){cpu_set_t s;CPU_ZERO(&s);CPU_SET(a->cpu,&s);sched_setaffinity(0,sizeof s,&s);}
 char b[4096];struct stat sb;for(int i=-500;i<N;i++){unsigned long t0=t();int f=open(F,O_RDONLY);unsigned long t1=t();if(f<0){perror("open");exit(1);}
 if(read(f,b,4096)<0)exit(1);unsigned long t2=t();close(f);unsigned long t3=t();stat(F,&sb);unsigned long t4=t();
 if(i>=0){long k=(long)a->id*N+i;S[0][k]=t1-t0;S[1][k]=t2-t1;S[2][k]=t3-t2;S[3][k]=t4-t3;}}return 0;}
int main(int c,char**v){F=v[1];int cpu=atoi(v[2]);N=atoi(v[3]);int T=c>4?atoi(v[4]):1;for(int i=0;i<4;i++)S[i]=malloc(8L*N*T);
 pthread_t h[64];struct a a[64];for(int i=0;i<T;i++){a[i]=(struct a){i,cpu<0?-1:T==1?cpu:i};pthread_create(h+i,0,w,a+i);}for(int i=0;i<T;i++)pthread_join(h[i],0);
 const char*n[]={"open","read","close","stat"};for(int i=0;i<4;i++)st(n[i],S[i],(long)N*T);
 unsigned long m=~0UL;for(int i=0;i<10000;i++){unsigned long x=t(),y=t();if(y-x<m)m=y-x;}printf("  timer overhead %lu cycles\n",m);}

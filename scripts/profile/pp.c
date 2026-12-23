// Floor for one round trip between two threads: futex ping-pong. pp CPU_A CPU_B
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <sched.h>
#include <pthread.h>
#include <unistd.h>
#include <sys/syscall.h>
#include <linux/futex.h>
#include <x86intrin.h>
static int A,B;static void pin(int c){cpu_set_t s;CPU_ZERO(&s);CPU_SET(c,&s);sched_setaffinity(0,sizeof s,&s);}
static void wt(int*f,int v){while(__atomic_load_n(f,__ATOMIC_ACQUIRE)==v)syscall(SYS_futex,f,FUTEX_WAIT_PRIVATE,v,0,0,0);}
static void wk(int*f,int v){__atomic_store_n(f,v,__ATOMIC_RELEASE);syscall(SYS_futex,f,FUTEX_WAKE_PRIVATE,1,0,0,0);}
static void*o(void*p){pin(*(int*)p);for(int i=0;i<200000;i++){wt(&A,i);wk(&B,i+1);}return 0;}
int main(int c,char**v){int a=atoi(v[1]),b=atoi(v[2]);pthread_t t;pin(a);pthread_create(&t,0,o,&b);unsigned x;unsigned long s=__rdtscp(&x);
 for(int i=0;i<200000;i++){wk(&A,i+1);wt(&B,i);}unsigned long e=__rdtscp(&x);printf("  cpus %d,%d: %.2f us round trip\n",a,b,(e-s)/200000.0/3250.006);}

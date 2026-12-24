// What an open costs, by kind: openbench DIR [ROUNDS] [THREADS].
//
// In DIR, on whatever filesystem that is: makes a small tree, then times, in
// ns per call, the best and the median of ROUNDS rounds of N calls of each:
//   open     of a file that's in the caches, 4 directories down
//   close    of what that opened, read-only
//   openw    for writing; closew its close
//   missing  a name that isn't there, and is known not to be
//   stat     as open's
//   read     open, read of 4 KiB, close
//   dir      open and close of a directory
//   create   a new file, by O_CREAT; closec its close
//   unlink   of those
//   nested   open of one while 64 others are open (a different slab state)
// Each thread has files of its own; times are each thread's.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

enum { N = 2000, FILES = 200, KINDS = 13 };
static const char *kind[KINDS] = { "open", "close", "openw", "closew", "missing", "stat", "read", "dir",
                                   "create", "closec", "unlink", "open64", "statmiss" };
static int rounds = 51, threads = 1;
static const char *top;
static pthread_barrier_t start;

static double now(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1e9 + t.tv_nsec;
}

static void die(const char *what) { perror(what); exit(1); }

struct result { double *of[KINDS]; };

static void *run(void *arg)
{
    struct result *r = arg;
    static __thread char f[FILES][256], c[FILES][256], m[FILES][256], buf[4096];
    static __thread int fd[N];
    char d[200];
    int id, i, k, j;
    struct stat st;

    id = gettid();
    snprintf(d, sizeof d, "%s/t%d", top, id);           if (mkdir(d, 0755)) die(d);
    strcat(d, "/include"); if (mkdir(d, 0755)) die(d);
    strcat(d, "/linux");   if (mkdir(d, 0755)) die(d);
    strcat(d, "/sub");     if (mkdir(d, 0755)) die(d);
    memset(buf, 'x', sizeof buf);
    for (i = 0; i < FILES; i++) {
        snprintf(f[i], 256, "%s/file-%d.h", d, i);
        snprintf(m[i], 256, "%s/missing-%d.h", d, i);
        snprintf(c[i], 256, "%s/new-%d.o", d, i);
        int x = open(f[i], O_WRONLY | O_CREAT, 0644);
        if (x < 0 || write(x, buf, sizeof buf) != sizeof buf) die(f[i]);
        close(x);
    }
    for (k = 0; k < KINDS; k++) r->of[k] = calloc(rounds, sizeof(double));
    pthread_barrier_wait(&start);

    for (int n = 0; n < rounds; n++) {
        double t[KINDS] = { 0 }, a, b, e;
#define TIMED(k, body) do { a = now(); body; t[k] += now() - a; } while (0)
        for (int w = 0; w < 2; w++) {
            for (j = 0; j < N; j += 50) {
                a = now();
                for (i = 0; i < 50; i++) if ((fd[i] = open(f[(j + i) % FILES], w ? O_RDWR : O_RDONLY)) < 0) die("open");
                b = now();
                for (i = 0; i < 50; i++) close(fd[i]);
                e = now();
                t[w * 2] += b - a; t[w * 2 + 1] += e - b;
            }
        }
        TIMED(4, for (j = 0; j < N; j++) if (open(m[j % FILES], O_RDONLY) >= 0 || errno != ENOENT) die("missing"));
        TIMED(5, for (j = 0; j < N; j++) if (stat(f[j % FILES], &st)) die("stat"));
        TIMED(6, for (j = 0; j < N; j++) { int x = open(f[j % FILES], O_RDONLY);
              if (read(x, buf, sizeof buf) != sizeof buf) die("read"); close(x); });
        TIMED(7, for (j = 0; j < N; j++) { int x = open(d, O_RDONLY | O_DIRECTORY); if (x < 0) die("dir"); close(x); });
        for (j = 0; j < N; j += FILES) {
            TIMED(8, for (i = 0; i < FILES; i++) if ((fd[i] = open(c[i], O_WRONLY | O_CREAT | O_EXCL, 0644)) < 0) die("create"));
            TIMED(9, for (i = 0; i < FILES; i++) close(fd[i]));
            TIMED(10, for (i = 0; i < FILES; i++) if (unlink(c[i])) die("unlink"));
        }
        for (i = 0; i < 64; i++) fd[i] = open(f[i], O_RDONLY);
        TIMED(11, for (j = 0; j < N; j++) close(open(f[j % FILES], O_RDONLY)));
        for (i = 0; i < 64; i++) close(fd[i]);
        TIMED(12, for (j = 0; j < N; j++) if (!stat(m[j % FILES], &st)) die("statmiss"));
        for (k = 0; k < KINDS; k++) r->of[k][n] = t[k] / N;
    }
    return NULL;
}

static int cmp(const void *a, const void *b) { double x = *(double *)a, y = *(double *)b; return (x > y) - (x < y); }

int main(int argc, char **argv)
{
    top = argc > 1 ? argv[1] : ".";
    if (argc > 2) rounds = atoi(argv[2]);
    if (argc > 3) threads = atoi(argv[3]);
    pthread_t *p = calloc(threads, sizeof *p);
    struct result *r = calloc(threads, sizeof *r);
    pthread_barrier_init(&start, NULL, threads);
    for (int i = 0; i < threads; i++) pthread_create(&p[i], NULL, run, &r[i]);
    for (int i = 0; i < threads; i++) pthread_join(p[i], NULL);
    for (int k = 0; k < KINDS; k++) {
        double *all = calloc((size_t)threads * rounds, sizeof(double));
        for (int i = 0; i < threads; i++) memcpy(all + i * rounds, r[i].of[k], rounds * sizeof(double));
        qsort(all, (size_t)threads * rounds, sizeof(double), cmp);
        printf("%s %.0f %.0f\n", kind[k], all[0], all[threads * rounds / 2]);
    }
}

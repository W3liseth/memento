// Provisoire : retard au réveil de plusieurs façons d'attendre, 60 fois par seconde.
#include <dispatch/dispatch.h>
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <mach/thread_policy.h>
#include <pthread.h>
#include <pthread/qos.h>
#include <stdio.h>
#include <time.h>
static mach_timebase_info_data_t tb;
static uint64_t ns(void) { return mach_absolute_time() * tb.numer / tb.denom; }
static void nap(uint64_t due) { uint64_t n = ns(); if (due > n) { struct timespec t = {0, (long)(due - n)}; nanosleep(&t, 0); } }
static void machw(uint64_t due) { mach_wait_until(due * tb.denom / tb.numer); }
static void bits(uint64_t due) { while (ns() < due) { struct timespec t = {0, 1000000}; nanosleep(&t, 0); } }
static void run(const char *name, void (*wait)(uint64_t)) {
  uint64_t start = ns(), sum = 0, worst = 0;
  for (int i = 1; i <= 180; i++) { uint64_t due = start + i * 1000000000ull / 60; wait(due); uint64_t l = ns() - due; sum += l; if (l > worst) worst = l; }
  printf("  %-34s moyen %6.2f ms, pire %6.2f ms\n", name, sum / 180e6, worst / 1e6); fflush(stdout);
}
static void *plain(void *a) { run("nanosleep", nap); run("mach_wait_until", machw); run("nanosleep 1 ms répété", bits); return 0; }
static void *qos(void *a) { int e = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0); printf("  (qos : %d)\n", e); run("prioritaire nanosleep", nap); return 0; }
static void *latency(void *a) { thread_latency_qos_policy_data_t p = {LATENCY_QOS_TIER_0}; int e = thread_policy_set(mach_thread_self(), THREAD_LATENCY_QOS_POLICY, (thread_policy_t)&p, THREAD_LATENCY_QOS_POLICY_COUNT); printf("  (latence : %d)\n", e); run("latence 0 nanosleep", nap); return 0; }
static void *rt(void *a) {
  double k = (double)tb.denom / tb.numer; thread_time_constraint_policy_data_t p = {(uint32_t)(16.6e6 * k), (uint32_t)(3e6 * k), (uint32_t)(8e6 * k), 1};
  int e = thread_policy_set(mach_thread_self(), THREAD_TIME_CONSTRAINT_POLICY, (thread_policy_t)&p, THREAD_TIME_CONSTRAINT_POLICY_COUNT);
  printf("  (temps réel : %d)\n", e); run("temps réel nanosleep", nap); run("temps réel mach_wait_until", machw); return 0; }
static void strict(void) {
  dispatch_semaphore_t done = dispatch_semaphore_create(0); __block int n = 0; __block uint64_t sum = 0, worst = 0;
  dispatch_source_t t = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, DISPATCH_TIMER_STRICT, dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0));
  uint64_t start = ns(); dispatch_source_set_timer(t, dispatch_time(DISPATCH_TIME_NOW, 16666667), 16666667, 0);
  dispatch_source_set_event_handler(t, ^{ n++; uint64_t d = (ns() - start) % 16666667; sum += d; if (d > worst) worst = d; if (ns() - start > 3000000000ull) { dispatch_source_cancel(t); dispatch_semaphore_signal(done); } });
  dispatch_resume(t); dispatch_semaphore_wait(done, DISPATCH_TIME_FOREVER);
  printf("  minuterie stricte : %d réveils sur 180\n", n); fflush(stdout); }
int main(int c, char **v) {
  if (c > 1) freopen(v[1], "w", stdout);
  mach_timebase_info(&tb); void *(*all[])(void *) = {plain, qos, latency, rt};
  for (int i = 0; i < 4; i++) { pthread_t t; pthread_create(&t, 0, all[i], 0); pthread_join(t, 0); }
  strict(); return 0; }

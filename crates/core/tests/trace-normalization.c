/* Minimal arm64 ELF fixture for an ordinary callback sharing a tracepoint ABI. */
typedef void (*callback_t)(void);
struct tracepoint { unsigned long enabled; };
extern struct tracepoint __tracepoint_r1;
__attribute__((used, section(".modinfo")))
static const char module_name[] = "name=r1_trace";

__attribute__((noinline)) void __traceiter_r1(callback_t callback)
{
    callback();
}

__attribute__((noinline)) void checked(callback_t trace, callback_t ordinary)
{
#ifdef NO_TRACE_REF
    trace();
#else
    if (__tracepoint_r1.enabled)
        trace();
#endif
#ifndef DROP_ORDINARY
    ordinary();
#endif
}

/* A real tracepoint load chain mixed with an ordinary callback of the same type. */
typedef void (*callback_t)(void *);
struct tracepoint_func {
    callback_t func;
    void *data;
    int priority;
};
struct tracepoint {
    unsigned long padding[9];
    struct tracepoint_func *funcs;
};
struct tracepoint __tracepoint_linked;
__attribute__((used, section(".modinfo")))
static const char module_name[] = "name=linked_trace";

__attribute__((noinline)) void __traceiter_linked(callback_t ordinary, void *data)
{
    struct tracepoint_func *probe = __tracepoint_linked.funcs;
    if (probe) {
        do {
            probe->func(probe->data);
            probe++;
        } while (probe->func);
    }
#ifdef ITERATOR_ORDINARY
    ordinary(data);
#endif
}

__attribute__((noinline)) void checked(callback_t ordinary, void *data)
{
#ifdef STATIC_KEY
    /* The target can follow RET in the linked function. Both paths are live. */
    asm goto("1: nop\n"
             ".pushsection __jump_table,\"aw\"\n"
             ".balign 8\n"
             ".long 1b - .\n"
             ".long %l[enabled] - .\n"
             ".quad 0\n"
             ".popsection\n" : : : : enabled);
    goto ordinary_call;
enabled:
#endif
    {
        struct tracepoint_func *probe = __tracepoint_linked.funcs;
        if (probe) {
#ifdef WRONG_TRACE
            ((void (*)(void *, unsigned long))probe->func)(probe->data, 1);
#else
            probe->func(probe->data);
#endif
        }
    }
#ifdef STATIC_KEY
ordinary_call:
#endif
#ifndef DROP_ORDINARY
#ifdef WRONG_ORDINARY
    ((void (*)(unsigned long))ordinary)(1);
#else
    ordinary(data);
#endif
#endif
}

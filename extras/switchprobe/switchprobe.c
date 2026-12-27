/* switchprobe: measures what it costs to switch between the 68k and the PowerPC (issue #742).
 *
 * It times loops of RunPPC (a PowerPC function called from 68k code) and Run68K (the other way)
 * with a function that does nothing, then again with a varying amount of data modified in the
 * caller's cache before each call, as powerpc.library has to write that back for the other CPU.
 *
 * It is a 68k program for any powerpc.library: WarpOS, the Sonnet library, PiStorm's. The PowerPC
 * code is raw words, so it needs no PowerPC compiler. See README.md. */
#include <devices/timer.h>
#include <exec/execbase.h>
#include <exec/memory.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <proto/timer.h>
#include <stdio.h>
#include <string.h>
#include <utility/tagitem.h>

#define PROBE_VERSION 1

static const char version[] __attribute__((used)) = "$VER: switchprobe 1.0 (27.12.2026)";

struct Device *TimerBase;
static struct Library *PowerPCBase;

/* powerpc.library: the structure and numbers of powerpc/powerpc.h that are used here. */
struct Args { /* struct PPCArgs */
    APTR code;
    LONG offset;
    ULONG flags;
    APTR stack;
    ULONG stack_size;
    ULONG regs[15]; /* [0] r3, [1] r4, [8] r5, [9] r6, [2] r22 */
    double fregs[8];
};
#define INFO_CPU (TAG_USER + 0x102000)
#define INFO_PVR (TAG_USER + 0x102001)
#define INFO_ICACHE (TAG_USER + 0x102002)
#define INFO_DCACHE (TAG_USER + 0x102003)
#define INFO_BUSCLOCK (TAG_USER + 0x102006)
#define INFO_CPUCLOCK (TAG_USER + 0x102007)

static LONG run_ppc(struct Args *args)
{
    register LONG d0 __asm("d0");
    register struct Args *a0 __asm("a0") = args;
    register struct Library *a6 __asm("a6") = PowerPCBase;
    __asm volatile("jsr a6@(-30:W)" : "=r"(d0), "+r"(a0) : "r"(a6) : "d1", "a1", "cc", "memory");
    return d0;
}

/* Aligned to 32 bytes, so that no cache line is shared with other data. */
static APTR alloc_vec32(ULONG size)
{
    register ULONG d0 __asm("d0") = size;
    register ULONG d1 __asm("d1") = MEMF_PUBLIC | MEMF_CLEAR;
    register struct Library *a6 __asm("a6") = PowerPCBase;
    __asm volatile("jsr a6@(-54:W)" : "+r"(d0), "+r"(d1) : "r"(a6) : "a0", "a1", "cc", "memory");
    return (APTR)d0;
}

static void free_vec32(APTR block)
{
    register APTR a1 __asm("a1") = block;
    register struct Library *a6 __asm("a6") = PowerPCBase;
    if (block)
        __asm volatile("jsr a6@(-60:W)" : "+r"(a1) : "r"(a6) : "d0", "d1", "a0", "cc", "memory");
}

/* --- The PowerPC code. `const`, so that it is in the code hunk. --- */

#define PPC_LINE 32
#define DONE 0x1234

/* r3 = times, r4 = buffer, r5 = lines: writes to each line, that many times. r3 = DONE. With no
 * lines this is the function that does nothing. */
static const ULONG ppc_fill[] __attribute__((aligned(4))) = {
    0x2C050000, /*          cmpwi  r5,0       */
    0x41820024, /*          beq    done       */
    0x7CA903A6, /* outer:   mtctr  r5         */
    0x7C862378, /*          mr     r6,r4      */
    0x90660000, /* inner:   stw    r3,0(r6)   */
    0x38C60020, /*          addi   r6,r6,32   */
    0x4200FFF8, /*          bdnz   inner      */
    0x3463FFFF, /*          addic. r3,r3,-1   */
    0x4082FFE8, /*          bne    outer      */
    0x60000000, /*          nop               */
    0x38601234, /* done:    li     r3,0x1234  */
    0x4E800020, /*          blr               */
};

/* r3 = times, r4 = struct Args of the 68k function, r5 = powerpc.library, r6 = buffer, r22 = lines:
 * writes to each line and calls Run68K, that many times. r3 = the statuses, or'ed. */
static const ULONG ppc_run68k[] __attribute__((aligned(4))) = {
    0x7C0802A6, /*          mflr   r0             */
    0x90010008, /*          stw    r0,8(r1)       */
    0x9421FFA0, /*          stwu   r1,-96(r1)     */
    0xBEC10038, /*          stmw   r22,56(r1)     */
    0x7C7F1B78, /*          mr     r31,r3         */
    0x7C9E2378, /*          mr     r30,r4         */
    0x7CBD2B78, /*          mr     r29,r5         */
    0x7CDC3378, /*          mr     r28,r6         */
    0x3B400000, /*          li     r26,0          */
    0x2C160000, /* loop:    cmpwi  r22,0          */
    0x41820018, /*          beq    call           */
    0x7EC903A6, /*          mtctr  r22            */
    0x7F86E378, /*          mr     r6,r28         */
    0x93E60000, /* inner:   stw    r31,0(r6)      */
    0x38C60020, /*          addi   r6,r6,32       */
    0x4200FFF8, /*          bdnz   inner          */
    0x7FA3EB78, /* call:    mr     r3,r29         */
    0x7FC4F378, /*          mr     r4,r30         */
    0x801DFED6, /*          lwz    r0,-298(r29)   */
    0x7C0803A6, /*          mtlr   r0             */
    0x4E800021, /*          blrl                  */
    0x7F5A1B78, /*          or     r26,r26,r3     */
    0x37FFFFFF, /*          addic. r31,r31,-1     */
    0x4082FFC8, /*          bne    loop           */
    0x7F43D378, /*          mr     r3,r26         */
    0xBAC10038, /*          lmw    r22,56(r1)     */
    0x38210060, /*          addi   r1,r1,96       */
    0x80010008, /*          lwz    r0,8(r1)       */
    0x7C0803A6, /*          mtlr   r0             */
    0x4E800020, /*          blr                   */
};

/* r3 = powerpc.library, r4 = tags: GetInfo, which only PowerPC code can call. */
static const ULONG ppc_get_info[] __attribute__((aligned(4))) = {
    0x8003FDB0, /*          lwz    r0,-592(r3)    */
    0x7C0903A6, /*          mtctr  r0             */
    0x4E800420, /*          bctr                  */
};

/* --- The 68k functions that Run68K calls. --- */

static volatile ULONG called;
static void nothing_68k(void) {}
static void count_68k(void) { called++; }

/* --- Measuring --- */

#define LINE_68K 16
static struct Args *args, *args_68k;
static volatile ULONG *buffer_68k; /* only written by the 68k */
static ULONG *buffer_ppc;          /* only written by the PowerPC */
static ULONG eclock;               /* ticks a second */
static ULONG least_ticks;
static LONG failed;
static LONG stopped;

/* The C library would end the program at a Ctrl-C from within printf, and leave the memory and
 * the library open. measure() looks for it instead. */
void __chkabort(void) {}

static ULONG now(void)
{
    struct EClockVal value;
    eclock = ReadEClock(&value);
    return value.ev_lo; /* wraps after 100 minutes, which a difference doesn't mind */
}

static void fill_68k(ULONG bytes)
{
    volatile ULONG *at = buffer_68k, *end = buffer_68k + bytes / 4;
    for (; at < end; at += LINE_68K / 4)
        *at = bytes;
}

static void call_fill(ULONG times, ULONG bytes)
{
    args->code = (APTR)ppc_fill;
    args->regs[0] = times;
    args->regs[1] = (ULONG)buffer_ppc;
    args->regs[8] = bytes / PPC_LINE;
    if (run_ppc(args) != 0 || args->regs[0] != DONE)
        failed = 1;
}

typedef void (*Test)(ULONG times, ULONG bytes);

/* The 68k writes, then calls. */
static void t_runppc(ULONG times, ULONG bytes)
{
    while (times--) {
        fill_68k(bytes);
        call_fill(1, 0);
    }
}
static void t_fill_68k(ULONG times, ULONG bytes)
{
    while (times--)
        fill_68k(bytes);
}

/* The PowerPC function writes, then returns. */
static void t_runppc_ppc_writes(ULONG times, ULONG bytes)
{
    while (times--)
        call_fill(1, bytes);
}
static void t_fill_ppc(ULONG times, ULONG bytes) { call_fill(times, bytes); }

/* The PowerPC writes, then calls Run68K. */
static void t_run68k(ULONG times, ULONG bytes)
{
    args->code = (APTR)ppc_run68k;
    args->regs[0] = times;
    args->regs[1] = (ULONG)args_68k;
    args->regs[8] = (ULONG)PowerPCBase;
    args->regs[9] = (ULONG)buffer_ppc;
    args->regs[2] = bytes / PPC_LINE;
    if (run_ppc(args) != 0 || args->regs[0] != 0)
        failed = 1;
}

/* Prints the time of one round in microseconds with three decimals. */
static void print_time(ULONG ticks, ULONG times)
{
    unsigned long long ns = ticks * 1000000000ULL / eclock / times;

    printf(" %6lu.%03lu", (ULONG)(ns / 1000), (ULONG)(ns % 1000));
}

/* One line: the best and the worst of five runs. */
static void measure(const char *name, Test test, ULONG bytes)
{
    ULONG times = 1, ticks, best = ~0UL, worst = 0;
    int run;

    if (SetSignal(0, 0) & SIGBREAKF_CTRL_C)
        stopped = 1;
    if (stopped)
        return;
    for (;;) {
        ULONG start = now();
        test(times, bytes);
        ticks = now() - start;
        if (ticks >= least_ticks || times >= 1UL << 24 || failed)
            break;
        times *= 2;
    }
    for (run = 0; run < 5 && !failed; run++) {
        ULONG start = now();
        test(times, bytes);
        ticks = now() - start;
        if (ticks < best)
            best = ticks;
        if (ticks > worst)
            worst = ticks;
    }
    if (failed) {
        printf("%-22s %7lu failed\n", name, bytes);
        failed = 0;
    } else {
        printf("%-22s %7lu", name, bytes);
        print_time(best, times);
        print_time(worst, times);
        printf(" %8lu\n", times);
    }
    fflush(stdout);
}

static void print_machine(void)
{
    struct TagItem *tags = alloc_vec32(7 * sizeof *tags);
    const char *id = PowerPCBase->lib_IdString;
    int length = id ? strcspn(id, "\r\n") : 0;

    printf("exec %u.%u attnflags %04x eclock %lu\n", SysBase->LibNode.lib_Version,
           SysBase->LibNode.lib_Revision, SysBase->AttnFlags, eclock);
    printf("powerpc.library %u.%u %.*s\n", PowerPCBase->lib_Version, PowerPCBase->lib_Revision,
           length, id ? id : "");
    if (!tags || PowerPCBase->lib_Version < 10) { /* GetInfo is V10 */
        printf("ppc unknown\n");
    } else {
        static const ULONG names[6] = {INFO_CPU, INFO_PVR, INFO_CPUCLOCK,
                                       INFO_BUSCLOCK, INFO_ICACHE, INFO_DCACHE};
        int n;
        for (n = 0; n < 6; n++)
            tags[n].ti_Tag = names[n];
        tags[6].ti_Tag = TAG_DONE;
        args->code = (APTR)ppc_get_info;
        args->regs[0] = (ULONG)PowerPCBase;
        args->regs[1] = (ULONG)tags;
        if (run_ppc(args) != 0)
            printf("ppc unknown\n");
        else
            printf("ppc cpu %08lx pvr %08lx clock %lu bus %lu icache %lu dcache %lu\n",
                   tags[0].ti_Data, tags[1].ti_Data, tags[2].ti_Data, tags[3].ti_Data,
                   tags[4].ti_Data, tags[5].ti_Data);
    }
    free_vec32(tags);
}

/* Whether both ways work at all: a wrong answer here would make the times worthless. */
static int check(void)
{
    call_fill(1, 2 * PPC_LINE);
    if (failed || buffer_ppc[0] != 1 || buffer_ppc[PPC_LINE / 4] != 1 ||
        buffer_ppc[2 * PPC_LINE / 4] != 0) {
        printf("PowerPC code does not write what it should\n");
        return 0;
    }
    args_68k->code = (APTR)count_68k;
    t_run68k(10, 0);
    if (failed || called != 10) {
        printf("Run68K does not work: %lu calls of 10\n", called);
        return 0;
    }
    args_68k->code = (APTR)nothing_68k;
    return 1;
}

#define COUNT(a) (sizeof(a) / sizeof *(a))
static const ULONG sizes_68k[] = {1024, 4096, 8192, 32768};
static const ULONG sizes_ppc[] = {1024, 4096, 16384, 32768, 131072, 524288};

static int run(int quick)
{
    ULONG n, start, ticks;

    printf("switchprobe %d%s\n", PROBE_VERSION, quick ? " quick" : "");
    now();
    least_ticks = quick ? eclock / 1000 : eclock / 4;
    args = alloc_vec32(sizeof *args);
    args_68k = alloc_vec32(sizeof *args_68k);
    buffer_68k = alloc_vec32(sizes_68k[COUNT(sizes_68k) - 1]);
    buffer_ppc = alloc_vec32(sizes_ppc[COUNT(sizes_ppc) - 1]);
    if (!args || !args_68k || !buffer_68k || !buffer_ppc) {
        printf("out of memory\n");
        return 20;
    }
    /* Before anything else calls RunPPC, as print_machine() does. */
    start = now();
    call_fill(1, 0);
    ticks = now() - start;
    print_machine();
    if (failed) {
        printf("RunPPC does not work\n");
        return 20;
    }
    printf("first RunPPC");
    print_time(ticks, 1);
    printf(" us\n");
    if (!check())
        return 20;
    printf("%-22s %7s %10s %10s %8s\n", "# test", "bytes", "best us", "worst us", "rounds");
    measure("RunPPC", t_runppc, 0);
    measure("Run68K", t_run68k, 0);
    for (n = 0; n < COUNT(sizes_68k); n++) {
        measure("68k writes", t_fill_68k, sizes_68k[n]);
        measure("68k writes, RunPPC", t_runppc, sizes_68k[n]);
    }
    for (n = 0; n < COUNT(sizes_ppc); n++) {
        measure("PPC writes", t_fill_ppc, sizes_ppc[n]);
        measure("PPC writes, returns", t_runppc_ppc_writes, sizes_ppc[n]);
        measure("PPC writes, Run68K", t_run68k, sizes_ppc[n]);
    }
    if (stopped) {
        printf("# stopped\n");
        return 5;
    }
    printf("# done\n");
    return 0;
}

int main(void)
{
    LONG options[1] = {0};
    struct RDArgs *rdargs = ReadArgs("QUICK/S", options, NULL);
    struct timerequest request;
    int result;

    if (!rdargs) {
        PrintFault(IoErr(), "switchprobe");
        return 20;
    }
    FreeArgs(rdargs);
    memset(&request, 0, sizeof request);
    if (OpenDevice("timer.device", UNIT_ECLOCK, (struct IORequest *)&request, 0)) {
        printf("switchprobe: no timer.device\n");
        return 20;
    }
    TimerBase = request.tr_node.io_Device;
    PowerPCBase = OpenLibrary("powerpc.library", 0);
    if (PowerPCBase) {
        result = run(options[0] != 0);
        free_vec32(buffer_ppc);
        free_vec32((APTR)buffer_68k);
        free_vec32(args_68k);
        free_vec32(args);
        CloseLibrary(PowerPCBase);
    } else {
        printf("switchprobe: no powerpc.library\n");
        result = 20;
    }
    CloseDevice((struct IORequest *)&request);
    return result;
}

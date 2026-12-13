/* memprobe.c: measures what one data access costs in each class of RAM a
 * real Amiga has, for volamos's --mem-wait (issues #580, #581).
 *
 * For every exec memory region it times 32-bit reads and writes over a
 * 64 KiB block, at a stride of 4 bytes and of 16 bytes (the 68030/040/060
 * cache line), and prints nanoseconds per access with the loop's own cost
 * taken off. The program runs in user mode under the normal OS, so each
 * region is mapped as the system maps it: chip RAM cache-inhibited by
 * 68040.library/68060.library, fast RAM copyback. That is the cost a
 * program pays, which is what --mem-wait models.
 *
 * Reading the numbers:
 *  - A cache-inhibited region (usually chip and slow): r4 and r16 agree,
 *    w4 and w16 agree, and they are the cost of ONE bus access. These are
 *    the figures for --mem-wait chip=READns/WRITEns.
 *  - A cached region (fast RAM on a 68030/040/060): r16 is one line fill
 *    (the same figure as the --mem-wait presets), r4 is about a quarter
 *    of it, and w16 is a line fill plus the write-back of the line it
 *    evicts, so wb16 (w16 less r16) is what the write-back alone costs.
 *
 * Build: see build.sh. Run from a CLI with no other work going on; see
 * README.md for what to send back. */
#include <exec/types.h>
#include <exec/memory.h>
#include <exec/execbase.h>
#include <devices/timer.h>
#include <proto/exec.h>
#include <proto/timer.h>
#include <proto/dos.h>
#include <stdio.h>
#include <string.h>

#define BLOCK 65536UL
#define PASSES 4
#define RUNS 5

struct Device *TimerBase;

/* One pass: `count` accesses of `stride` bytes from `p`. Kind 0 is the
 * loop with no memory access, to find what the loop itself costs. */
static void pass(ULONG *p, ULONG count, ULONG stride, int kind)
{
    ULONG tmp = 0;
    switch (kind) {
    case 0:
        __asm__ volatile("1: move.l %2,%3\n\tadda.l %2,%0\n\tsubq.l #1,%1\n\tbne.b 1b"
                         : "+a"(p), "+d"(count), "+d"(stride), "+d"(tmp) : : "cc", "memory");
        break;
    case 1:
        __asm__ volatile("1: move.l (%0),%3\n\tadda.l %2,%0\n\tsubq.l #1,%1\n\tbne.b 1b"
                         : "+a"(p), "+d"(count), "+d"(stride), "+d"(tmp) : : "cc", "memory");
        break;
    default:
        __asm__ volatile("1: move.l %3,(%0)\n\tadda.l %2,%0\n\tsubq.l #1,%1\n\tbne.b 1b"
                         : "+a"(p), "+d"(count), "+d"(stride), "+d"(tmp) : : "cc", "memory");
        break;
    }
}

/* E-clock ticks for PASSES passes, the best of RUNS (the others have
 * interrupts and DMA in them). */
static ULONG ticks(ULONG *block, ULONG stride, int kind)
{
    ULONG best = 0xFFFFFFFFUL;
    int run, n;
    for (run = 0; run < RUNS; run++) {
        struct EClockVal t0, t1;
        Forbid();
        ReadEClock(&t0);
        for (n = 0; n < PASSES; n++)
            pass(block, BLOCK / stride, stride, kind);
        ReadEClock(&t1);
        Permit();
        if (t1.ev_lo - t0.ev_lo < best)
            best = t1.ev_lo - t0.ev_lo;
    }
    return best;
}

/* Nanoseconds per access, less the loop's own cost. */
static long per_access(ULONG *block, ULONG stride, int kind, ULONG hz)
{
    unsigned long long accesses = (unsigned long long)PASSES * (BLOCK / stride);
    unsigned long long m = ticks(block, stride, kind), c = ticks(block, stride, 0);
    if (m < c)
        return 0;
    return (long)((m - c) * 1000000000ULL / hz / accesses);
}

static const char *class_of(ULONG lower)
{
    if (lower < 0x200000UL) return "chip";
    if (lower >= 0xC00000UL && lower < 0xE00000UL) return "slow";
    if (lower >= 0x200000UL && lower < 0xA00000UL) return "fast (Zorro II)";
    if (lower >= 0x10000000UL) return "Zorro III or CPU card";
    return "motherboard or CPU card";
}

static const char *cpu_name(UWORD f)
{
    if (f & AFF_68060) return "68060";
    if (f & AFF_68040) return "68040";
    if (f & AFF_68030) return "68030";
    if (f & AFF_68020) return "68020";
    if (f & AFF_68010) return "68010";
    return "68000";
}

int main(void)
{
    struct timerequest tr;
    struct EClockVal dummy;
    struct MemHeader *mh;
    ULONG hz, cacr;
    int index = 0;

    memset(&tr, 0, sizeof(tr));
    if (OpenDevice("timer.device", UNIT_MICROHZ, (struct IORequest *)&tr, 0)) {
        printf("memprobe: cannot open timer.device\n");
        return 20;
    }
    TimerBase = tr.tr_node.io_Device;
    hz = ReadEClock(&dummy);

    cacr = SysBase->LibNode.lib_Version >= 37 ? CacheControl(0, 0) : 0;
    printf("memprobe 1\n");
    printf("cpu=%s attnflags=%04lx kickstart=%ld.%ld eclock_hz=%lu\n",
           cpu_name(SysBase->AttnFlags), (unsigned long)SysBase->AttnFlags,
           (long)SysBase->LibNode.lib_Version, (long)SysBase->SoftVer,
           (unsigned long)hz);
    /* CACRF_EnableI is bit 0 and CACRF_EnableD bit 8 of what CacheControl
     * reports. A cache that is off (no SetPatch, or CPU libraries not
     * installed) makes every region look like the uncached one. */
    printf("icache=%s dcache=%s cacr=%08lx\n", (cacr & 0x1) ? "on" : "off",
           (cacr & 0x100) ? "on" : "off", (unsigned long)cacr);
    printf("cpu_mhz=?  machine=?  (fill these two in by hand when you send this)\n\n");

    for (mh = (struct MemHeader *)SysBase->MemList.lh_Head; mh->mh_Node.ln_Succ;
         mh = (struct MemHeader *)mh->mh_Node.ln_Succ) {
        ULONG *block;
        Forbid();
        block = (mh->mh_Free >= BLOCK + 16) ? Allocate(mh, BLOCK) : NULL;
        Permit();
        printf("region=%d name=\"%s\" class=\"%s\" lower=%08lx upper=%08lx attr=%04lx pri=%d\n",
               index++, mh->mh_Node.ln_Name ? mh->mh_Node.ln_Name : "",
               class_of((ULONG)mh->mh_Lower), (unsigned long)mh->mh_Lower,
               (unsigned long)mh->mh_Upper, (unsigned long)mh->mh_Attributes,
               (int)mh->mh_Node.ln_Pri);
        if (!block) {
            printf("  skipped: not enough free memory for a 64 KiB block\n");
            continue;
        }
        {
            long r4 = per_access(block, 4, 1, hz), r16 = per_access(block, 16, 1, hz);
            long w4 = per_access(block, 4, 2, hz), w16 = per_access(block, 16, 2, hz);
            printf("  r4=%ld r16=%ld w4=%ld w16=%ld wb16=%ld   (ns per access)\n", r4, r16,
                   w4, w16, w16 > r16 ? w16 - r16 : 0L);
        }
        fflush(stdout);
        Forbid();
        Deallocate(mh, block, BLOCK);
        Permit();
    }
    CloseDevice((struct IORequest *)&tr);
    return 0;
}

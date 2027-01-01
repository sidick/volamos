/* A synchronous System() command, with its output to NIL: so that it is a process of
 * the same run, that crashes, waits for ever, or gets Ctrl-C (issue #799), or that
 * starts a process or a task that does (issue #802).
 *
 * Usage: sysfail SELF MODE     (SELF is the name of this program for System())
 */
#include <dos/dos.h>
#include <dos/dostags.h>
#include <exec/memory.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <string.h>

/* Crashes in supervisor mode, with the stack pointer gone too. */
static void bad_supervisor(void)
{
    register struct ExecBase *base __asm("a6") = SysBase;

    __asm volatile("move.l a5,-(sp)\n\tlea 1f(pc),a5\n\tjsr -30(a6)\n\tbra 2f\n"
                   "1:\tmove.l #0x1000,sp\n\tillegal\n2:\tmove.l (sp)+,a5"
                   : : "r"(base) : "d0", "d1", "a0", "a1", "memory", "cc");
}

/* Reads SR there, as a check that it still works. */
static long good_supervisor(void)
{
    register struct ExecBase *base __asm("a6") = SysBase;
    register long sr __asm("d0") = 0;

    __asm volatile("move.l a5,-(sp)\n\tlea 1f(pc),a5\n\tjsr -30(a6)\n\tbra 2f\n"
                   "1:\tmove.w sr,d0\n\trte\n2:\tmove.l (sp)+,a5"
                   : "+d"(sr) : "r"(base) : "d1", "a0", "a1", "memory", "cc");
    return sr & 0x2000;
}

static void crash(void)
{
    __asm volatile("illegal");
}

static void sleep_for_ever(void)
{
    Wait(0);
}

static void end_soon(void)
{
    Delay(5);
}

static void crash_late(void)
{
    Delay(20);
    __asm volatile("illegal");
}

/* Prints through the caller's end when it is over, if it gets that far. */
static void live_on(void)
{
    Delay(20);
    Write(Output(), (APTR)"still here\n", 11);
}

static struct Process *process(void (*entry)(void))
{
    return CreateNewProcTags(NP_Entry, (ULONG)entry, NP_StackSize, 4096, TAG_DONE);
}

static void add_task(void (*entry)(void))
{
    struct Task *task = AllocMem(sizeof *task + 2000, MEMF_PUBLIC | MEMF_CLEAR);

    task->tc_Node.ln_Type = NT_TASK;
    task->tc_Node.ln_Name = (char *)"task of a command";
    task->tc_SPLower = task + 1;
    task->tc_SPUpper = (char *)(task + 1) + 2000;
    task->tc_SPReg = task->tc_SPUpper;
    AddTask(task, (APTR)entry, 0);
}

static int command(const char *mode)
{
    int i;

    if (!strcmp(mode, "process") || !strcmp(mode, "two")) {
        /* One of them is in the middle of a wait as the other crashes. */
        if (!strcmp(mode, "two"))
            process(live_on);
        process(crash);
        Wait(SIGBREAKF_CTRL_E);
    }
    if (!strcmp(mode, "addtask")) {
        add_task(crash);
        Wait(SIGBREAKF_CTRL_E);
    }
    if (!strcmp(mode, "ended")) {
        /* Nobody is left to wake it then. */
        process(end_soon);
        Wait(SIGBREAKF_CTRL_E);
    }
    if (!strcmp(mode, "delay"))
        Delay(100);
    if (!strcmp(mode, "static")) {
        /* Its structure is in the program, and it gets no more time. */
        static struct Task task;
        static long stack[500];

        task.tc_Node.ln_Type = NT_TASK;
        task.tc_Node.ln_Pri = -1;
        task.tc_SPLower = stack;
        task.tc_SPUpper = task.tc_SPReg = stack + 500;
        AddTask(&task, (APTR)sleep_for_ever, 0);
        crash();
    }
    if (!strcmp(mode, "asleep")) {
        process(sleep_for_ever);
        Wait(SIGBREAKF_CTRL_E);
    }
    if (!strcmp(mode, "late")) {
        process(crash_late);
        return 3;
    }

    if (!strcmp(mode, "illegal"))
        __asm volatile("illegal");
    if (!strcmp(mode, "jump"))
        ((void (*)(void))0x7ffffff0)();
    if (!strcmp(mode, "supervisor"))
        bad_supervisor();
    if (!strcmp(mode, "task")) {
        /* Without its stack bounds it cannot even end. */
        FindTask(NULL)->tc_SPUpper = 0;
        PutStr((STRPTR)"x");
    }
    if (!strcmp(mode, "wait"))
        Wait(SIGBREAKF_CTRL_E);
    if (!strcmp(mode, "break"))
        for (i = 0; i < 500; i++) {
            if (CheckSignal(SIGBREAKF_CTRL_C))
                return 5;
            Delay(1);
        }
    PutStr((STRPTR)"hello\n");
    return 0;
}

int main(int argc, char **argv)
{
    char line[200];
    struct TagItem tags[] = {{SYS_Output, 0}, {TAG_DONE, 0}};
    BPTR nil = Open((STRPTR)"NIL:", MODE_NEWFILE);
    long code, error;

    if (argc != 3)
        return 20;
    if (!strcmp(argv[1], "run"))
        return command(argv[2]);
    sprintf(line, "%s run %s", argv[1], argv[2]);
    printf("start\n");
    fflush(stdout);
    if (!strcmp(argv[2], "lines"))
        /* In a Shell process, because of the directory. */
        sprintf(line, "SYS:\n%s run late\n%s run delay", argv[1], argv[1]);
    tags[0].ti_Data = strcmp(argv[2], "input") ? nil : Input();
    code = SystemTagList((STRPTR)line, tags);
    error = IoErr();
    printf("code %ld error %ld break %d\n", code, error, CheckSignal(SIGBREAKF_CTRL_C) != 0);
    if (!strcmp(argv[2], "supervisor"))
        printf("supervisor %lx\n", good_supervisor());
    if (!strcmp(argv[2], "two") || !strcmp(argv[2], "late"))
        Delay(50);
    printf("end\n");
    Close(nil);
    return 0;
}

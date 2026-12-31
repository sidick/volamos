/* handlerstart: how dos.library starts a handler (issue #115). It puts
 * DLT_DEVICE entries for `testhandler`, in its own directory, on the device
 * list and has GetDeviceProc() start them; the handler reports what it was
 * given. Then DoPkt(), SendPkt(), WaitPkt() and AbortPkt() to it. It prints
 * only what does not depend on the machine, so the output on a real Kickstart
 * is the expected one.
 *
 * `handlerstart use NAME:` only starts the handler of a device that is there
 * already and sends it a packet, and `handlerstart deaf` one that does not
 * answer ACTION_FLUSH: for volamos, which ends the handlers as the program ends.
 * `busy` and `orphan` are more of that.
 * `handlerstart task` has a task that is no process call DoPkt(), which the
 * autodoc and the AmigaDOS Manual allow; on a real Kickstart 3.1 it crashed the
 * machine, for a reason not looked into. Do not run those on a real system.
 *
 * Built with m68k-amigaos-gcc by build_testhandler.sh. */
#include <stdio.h>
#include <string.h>
#include <exec/memory.h>
#include <dos/dosextens.h>
#include <dos/dostags.h>
#include <dos/filehandler.h>
#include <proto/exec.h>
#include <proto/dos.h>
#include "testhandler.h"

static struct Report rep;
static struct Process *me;
static char handler[256];

static const char *yesno(LONG v) { return v ? "yes" : "no"; }

static struct DeviceNode *device(const char *name, const char *file, LONG globvec, ULONG mode)
{
    struct DeviceNode *d = (struct DeviceNode *)MakeDosEntry((STRPTR)name, DLT_DEVICE);
    UBYTE *b = AllocVec(256, MEMF_CLEAR);
    memset(&rep, 0, sizeof(rep));
    rep.magic = REPORT_MAGIC;
    rep.mode = mode;
    if (file) {
        b[0] = strlen(file);
        memcpy(b + 1, file, b[0]);
        d->dn_Handler = MKBADDR(b);
    }
    d->dn_StackSize = 6000;
    d->dn_Priority = 5;
    d->dn_Startup = (BPTR)&rep;
    d->dn_GlobalVec = globvec;
    if (!AddDosEntry((struct DosList *)d))
        printf("AddDosEntry(%s) failed\n", name);
    return d;
}

static struct DevProc *proc(const char *name, struct DevProc *prev)
{
    struct DevProc *dp;
    LONG err;
    SetIoErr(77);
    dp = GetDeviceProc((STRPTR)name, prev);
    err = IoErr();
    /* After a success IoErr() is whatever the search left there. */
    if (dp)
        printf("GetDeviceProc(%s): yes\n", name);
    else
        printf("GetDeviceProc(%s): no, IoErr %ld\n", name, err);
    return dp;
}

static void drop(struct DeviceNode *d)
{
    LockDosList(LDF_DEVICES | LDF_WRITE);
    RemDosEntry((struct DosList *)d);
    UnLockDosList(LDF_DEVICES | LDF_WRITE);
}

static void started(struct DeviceNode *d)
{
    printf(" process: name '%s', pri %ld, stack %ld, a0 %ld, d0 %ld, d1 %ld\n", rep.name, rep.pri,
           rep.stack, rep.a0, rep.d0, rep.d1);
    printf(" cli %ld, current dir %ld, home dir %ld, task number %ld\n", rep.cli, rep.curdir,
           rep.homedir, rep.tasknum);
    printf(" cis %ld, cos %ld, ces %ld, stack size %ld, flags %ld\n", rep.cis,
           rep.cos, rep.ces, rep.pr_stack, rep.flags);
    printf(" window %ld, console the caller's %s, filesystem the caller's %s\n",
           (LONG)rep.windowptr, yesno(rep.consoletask == (ULONG)me->pr_ConsoleTask),
           yesno(rep.filesystemtask == (ULONG)me->pr_FileSystemTask));
    printf(" packet: type %ld, res1 %ld, res2 %ld, path '%s'\n", rep.type, rep.res1, rep.res2,
           rep.path);
    printf(" arg2 is dn_Startup %s, arg3 is the node %s, arg4 %ld\n",
           yesno(rep.arg2 == (ULONG)&rep), yesno(rep.arg3 == (LONG)MKBADDR(d)), rep.arg4);
    printf(" sent by our port %s, node type %ld\n", yesno(rep.dport == (ULONG)&me->pr_MsgPort),
           (LONG)rep.msgtype);
    printf(" list free to the handler: %s\n", yesno(rep.list_read));
}

static void pkt(const char *what, struct MsgPort *port, LONG action)
{
    LONG r, err;
    SetIoErr(77);
    r = DoPkt(port, action, 1, 2, 3, 4, 5);
    err = IoErr();
    printf("%s: %ld, IoErr %ld\n", what, r, err);
}

/* A process that wants the device. */
static volatile LONG done;
static const char *want;
static struct MsgPort *volatile ports[2];
static void child(void)
{
    struct DevProc *dp = GetDeviceProc((STRPTR)want, NULL);
    ports[done] = dp ? dp->dvp_Port : NULL;
    done++;
}

/* `n` of them at once, for a handler that takes half a second to start. */
static struct DeviceNode *children(const char *name, const char *path, LONG globvec, LONG n)
{
    struct DeviceNode *d = device(name, handler, globvec, MODE_FILESYSTEM);
    rep.delay = 25;
    want = path;
    done = 0;
    while (n--)
        CreateNewProcTags(NP_Entry, (ULONG)child, NP_StackSize, 8000, TAG_DONE);
    Delay(5);
    return d;
}

static void at_once(LONG globvec, const char *name, const char *path)
{
    struct DeviceNode *d = children(name, path, globvec, 2);
    Delay(100);
    printf("two at once, global vector %ld: starts %ld, done %ld, same port %s\n", globvec,
           rep.starts, done, yesno(ports[0] == ports[1]));
    drop(d);
}

/* A task, which has no port of its own for the answer. */
static struct MsgPort *volatile task_port;
static volatile LONG task_result;
static void task(void)
{
    LONG r = DoPkt(task_port, ACTION_LATE, 1, 2, 3, 4, 6);
    Forbid();
    task_result = r;
    done = 1;
}

static void from_a_task(struct MsgPort *port)
{
    struct Task *t = AllocMem(sizeof(struct Task), MEMF_PUBLIC | MEMF_CLEAR);
    char *stack = AllocMem(8000, MEMF_PUBLIC);
    t->tc_Node.ln_Type = NT_TASK;
    t->tc_Node.ln_Name = "handlerstart task";
    t->tc_MemEntry.lh_Head = (struct Node *)&t->tc_MemEntry.lh_Tail;
    t->tc_MemEntry.lh_TailPred = (struct Node *)&t->tc_MemEntry.lh_Head;
    t->tc_SPLower = stack;
    t->tc_SPUpper = t->tc_SPReg = stack + 8000;
    task_port = port;
    done = 0;
    AddTask(t, (APTR)task, NULL);
    while (!done)
        Delay(1);
    printf("DoPkt from a task: %ld\n", task_result);
}

int main(int argc, char **argv)
{
    struct DeviceNode *d;
    struct DevProc *dp, *dp2;
    struct MsgPort *port;
    struct DosPacket *p, *q;
    struct MsgPort *other;
    BPTR cur;

    me = (struct Process *)FindTask(NULL);
    if (argc > 2 && strcmp(argv[1], "use") == 0) {
        dp = proc(argv[2], NULL);
        if (dp == NULL)
            return 20;
        pkt("DoPkt", dp->dvp_Port, ACTION_SUM);
        FreeDeviceProc(dp);
        return 5;
    }
    NameFromLock(GetProgramDir(), handler, sizeof(handler));
    AddPart(handler, "testhandler", sizeof(handler));

    if (argc > 2 && strcmp(argv[1], "lock") == 0) {
        LONG lock = Lock(argv[2], SHARED_LOCK);
        printf("Lock: %ld, IoErr %ld\n", lock, IoErr());
        return 0;
    }
    if (argc > 2 && strcmp(argv[1], "listed") == 0) {
        struct DosList *entry = LockDosList(LDF_DEVICES | LDF_READ);
        entry = FindDosEntry(entry, argv[2], LDF_DEVICES);
        printf("%s on the list: %s, dol_Task set: %s\n", argv[2], entry ? "yes" : "no",
               entry && entry->dol_Task ? "yes" : "no");
        UnLockDosList(LDF_DEVICES | LDF_READ);
        return 0;
    }
    if (argc > 1 && strcmp(argv[1], "busy") == 0) {
        /* The deaf one first, and then one that keeps the machine busy. */
        static struct Report busy;
        device("HtDeaf", handler, -1, MODE_DEAF);
        proc("HTDEAF:", NULL);
        d = device("HtBusy", handler, -1, MODE_BUSY);
        busy = rep;
        rep.mode = MODE_DEAF;
        d->dn_Startup = (BPTR)&busy;
        return proc("HTBUSY:", NULL) ? 5 : 20;
    }
    if (argc > 1 && strcmp(argv[1], "orphan") == 0) {
        /* The process that wants the handler is gone before it has started. */
        struct Process *p;
        d = device("HtDeaf", handler, -1, MODE_DEAF);
        rep.delay = 25;
        want = "HTDEAF:";
        p = CreateNewProcTags(NP_Entry, (ULONG)child, NP_StackSize, 8000, TAG_DONE);
        Delay(5);
        RemTask((struct Task *)p);
        Delay(50);
        printf("started all the same: %s\n", yesno(d->dn_Task != NULL));
        return 5;
    }
    if (argc > 1 && strcmp(argv[1], "deaf") == 0) {
        device("HtDeaf", handler, -1, MODE_DEAF);
        return proc("HTDEAF:", NULL) ? 5 : 20;
    }

    if (argc > 1 && strcmp(argv[1], "task") == 0) {
        device("HtTask", handler, -1, MODE_FILESYSTEM);
        dp = proc("HTTASK:", NULL);
        from_a_task(dp->dvp_Port);
        return 0;
    }

    /* A filesystem. */
    d = device("HtOne", handler, -1, MODE_FILESYSTEM);
    dp = proc("htone:some/File", NULL);
    if (dp == NULL)
        return 20;
    started(d);
    printf(" port is the handler's %s, lock %ld, flags %ld, node %s\n",
           yesno(dp->dvp_Port == rep.port), dp->dvp_Lock, dp->dvp_Flags,
           yesno(dp->dvp_DevNode == (struct DosList *)d));
    printf(" seglist set %s, starts %ld\n", yesno(d->dn_SegList), rep.starts);
    port = dp->dvp_Port;
    FreeDeviceProc(dp);
    dp = proc("HTONE:", NULL);
    printf(" starts %ld, same port %s\n", rep.starts, yesno(dp && dp->dvp_Port == port));
    dp2 = proc("HTONE:", dp);
    SetIoErr(77);
    printf("DeviceProc: %s, ", yesno(DeviceProc((STRPTR)"HtOne:x") == port));
    printf("IoErr %ld\n", IoErr());

    /* Packets. */
    pkt("DoPkt", port, ACTION_SUM);
    printf(" type %ld, args %ld %ld %ld %ld %ld, our port %s\n", rep.ptype, rep.pargs[0],
           rep.pargs[1], rep.pargs[2], rep.pargs[3], rep.pargs[4],
           yesno(rep.pport == (ULONG)&me->pr_MsgPort));
    pkt("DoPkt, answered late", port, ACTION_LATE);
    pkt("DoPkt, not known", port, 4999);

    p = AllocDosObject(DOS_STDPKT, NULL);
    q = AllocDosObject(DOS_STDPKT, NULL);
    p->dp_Type = ACTION_LATE; p->dp_Arg1 = 10;
    q->dp_Type = ACTION_SUM; q->dp_Arg1 = 20;
    SetIoErr(77);
    SendPkt(p, port, &me->pr_MsgPort);
    printf("SendPkt: IoErr %ld", IoErr());
    printf(", dp_Port ours %s\n", yesno(p->dp_Port == &me->pr_MsgPort));
    SendPkt(q, port, &me->pr_MsgPort);
    SetIoErr(77);
    AbortPkt(port, q);
    printf("AbortPkt: IoErr %ld\n", IoErr());
    SetIoErr(77);
    printf("WaitPkt: the first %s, ", yesno(WaitPkt() == p));
    printf("IoErr %ld, res1 %ld, res2 %ld\n", IoErr(), p->dp_Res1, p->dp_Res2);
    printf("WaitPkt: the second %s, res1 %ld\n", yesno(WaitPkt() == q), q->dp_Res1);
    other = CreateMsgPort();
    p->dp_Type = ACTION_SUM;
    SendPkt(p, port, other);
    WaitPort(other);
    printf("SendPkt to another port: %s\n",
           yesno((struct DosPacket *)GetMsg(other)->mn_Node.ln_Name == p));

    /* A relative name is the current directory's, not the device's. */
    dp = proc("HTONE", NULL);
    printf(" the handler's port %s\n", yesno(dp && dp->dvp_Port == port));
    if (dp) FreeDeviceProc(dp);

    pkt("ACTION_DIE", port, ACTION_DIE);
    printf(" task cleared %s, ended %ld\n", yesno(d->dn_Task == NULL), rep.ended);
    dp = proc("HTONE:", NULL);
    printf(" started again %ld\n", rep.starts);
    if (dp) {
        pkt("ACTION_DIE", dp->dvp_Port, ACTION_DIE);
        FreeDeviceProc(dp);
    }
    drop(d);

    /* One that is started for each use, and one the list is open to. */
    d = device("HtTwo", handler, -2, MODE_PER_OPEN);
    dp = proc("HTTWO:a", NULL);
    dp2 = proc("HTTWO:b", NULL);
    printf(" list free to the handler: %s, starts %ld, two ports %s, task set %s, path '%s'\n",
           yesno(rep.list_read), rep.starts, yesno(dp && dp2 && dp->dvp_Port != dp2->dvp_Port),
           yesno(d->dn_Task != NULL), rep.path);
    if (dp) { pkt("ACTION_DIE", dp->dvp_Port, ACTION_DIE); FreeDeviceProc(dp); }
    if (dp2) { pkt("ACTION_DIE", dp2->dvp_Port, ACTION_DIE); FreeDeviceProc(dp2); }
    drop(d);

    d = device("HtTen", handler, -2, MODE_PER_OPEN);
    SetIoErr(77);
    printf("Rename(HTTEN:a, HTTEN:b): %ld", (LONG)Rename("HTTEN:a", "HTTEN:b"));
    printf(", IoErr %ld\n starts %ld, packets %ld\n", IoErr(), rep.starts, rep.packets);

    d = device("HtFour", handler, -1, MODE_OTHER_PORT);
    dp = proc("HTFOUR:", NULL);
    printf(" the port in dp_Arg4 %s, in dol_Task %s\n", yesno(dp && dp->dvp_Port == rep.port),
           yesno(dp && dp->dvp_Port == d->dn_Task));
    if (dp) { pkt("DoPkt to dp_Arg4", rep.port, ACTION_SUM);
              pkt("ACTION_DIE", rep.port, ACTION_DIE); FreeDeviceProc(dp); }
    drop(d);

    at_once(-1, "HtSeven", "HTSEVEN:");
    at_once(-2, "HtEight", "HTEIGHT:");
    d = children("HtNine", "HTNINE:", -1, 1);
    LockDosList(LDF_DEVICES | LDF_WRITE);
    printf("removed during a start: %s", yesno(RemDosEntry((struct DosList *)d)));
    printf(", answered by then %s\n", yesno(d->dn_Task != NULL));
    UnLockDosList(LDF_DEVICES | LDF_WRITE);

    /* Ones that do not start. */
    d = device("HtThree", handler, -1, MODE_FAIL);
    proc("HTTHREE:", NULL);
    printf(" starts %ld, task %ld\n", rep.starts, (LONG)d->dn_Task);
    drop(d);
    d = device("HtFive", "L:no-such-handler", -1, MODE_FILESYSTEM);
    proc("HTFIVE:", NULL);
    drop(d);
    d = device("HtSix", NULL, -1, MODE_FILESYSTEM);
    proc("HTSIX:", NULL);
    drop(d);
    me->pr_WindowPtr = (APTR)-1; /* no "please insert volume" */
    proc("HTNONE:", NULL);
    me->pr_WindowPtr = NULL;
    return 0;
}

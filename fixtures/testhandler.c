/* testhandler: a handler for handlerstart and for volamos's `-D ...,handler=`
 * (issue #115). It has no C startup, as a handler's file has none: DOS starts
 * it at its first byte and sends the startup packet to its pr_MsgPort.
 *
 * With dol_Startup the address of a struct Report (testhandler.h) it writes
 * down how it was started. With a FileSysStartupMsg it opens the device, as a
 * filesystem does, and writes to the partition's first block at
 * ACTION_FLUSH and to its second at ACTION_DIE, so that a test can see that
 * both came before the run ended.
 *
 * Built with m68k-amigaos-gcc by build_testhandler.sh. */
#include <exec/execbase.h>
#include <exec/memory.h>
#include <exec/io.h>
#include <devices/trackdisk.h>
#include <dos/dosextens.h>
#include <dos/filehandler.h>
#include <proto/exec.h>
#include <proto/dos.h>
#include "testhandler.h"

/* The first code in the file. */
__asm__(".text\n"
        "\tmove.l d1,-(sp)\n\tmove.l d0,-(sp)\n\tmove.l a0,-(sp)\n"
        "\tjsr _handler\n\tlea 12(sp),sp\n\trts\n");

struct ExecBase *SysBase;
struct DosLibrary *DOSBase;

static void copy(char *to, const char *from, LONG n)
{
    while (n-- > 0)
        *to++ = *from++;
    *to = 0;
}

static struct DosPacket *next(struct MsgPort *port)
{
    WaitPort(port);
    return (struct DosPacket *)GetMsg(port)->mn_Node.ln_Name;
}

/* Writes `text` to block `block` of the partition. */
static LONG put(struct IOStdReq *io, struct DosEnvec *env, ULONG block, const char *text)
{
    static ULONG buf[128];
    LONG i;
    for (i = 0; i < 128; i++)
        buf[i] = 0;
    for (i = 0; text[i]; i++)
        ((char *)buf)[i] = text[i];
    io->io_Command = CMD_WRITE;
    io->io_Data = buf;
    io->io_Length = 512;
    io->io_Offset = (env->de_LowCyl * env->de_Surfaces * env->de_BlocksPerTrack + block) * 512;
    return DoIO((struct IORequest *)io);
}

void handler(ULONG a0, ULONG d0, ULONG d1)
{
    struct Process *me;
    struct MsgPort *port;
    struct MsgPort *devport = NULL;
    struct IOStdReq *io = NULL;
    struct DosPacket *pkt;
    struct DeviceNode *node;
    struct Report *r = NULL;
    struct DosEnvec *env = NULL;
    LONG i, running = 1;

    SysBase = *(struct ExecBase **)4;
    me = (struct Process *)FindTask(NULL);
    port = &me->pr_MsgPort;
    pkt = next(port);
    DOSBase = (struct DosLibrary *)OpenLibrary("dos.library", 36);
    node = (struct DeviceNode *)BADDR(pkt->dp_Arg3);

    if (pkt->dp_Arg2 > 64 && *(ULONG *)pkt->dp_Arg2 == REPORT_MAGIC) {
        const UBYTE *path = (const UBYTE *)BADDR(pkt->dp_Arg1);
        void *l;
        r = (struct Report *)pkt->dp_Arg2;
        r->starts++;
        r->a0 = a0; r->d0 = d0; r->d1 = d1;
        r->pri = me->pr_Task.tc_Node.ln_Pri;
        r->stack = (LONG)me->pr_Task.tc_SPUpper - (LONG)me->pr_Task.tc_SPLower;
        r->cli = me->pr_CLI; r->curdir = me->pr_CurrentDir; r->homedir = me->pr_HomeDir;
        r->tasknum = me->pr_TaskNum;
        r->seglist0 = ((LONG *)BADDR(me->pr_SegList))[0];
        r->cis = me->pr_CIS; r->cos = me->pr_COS; r->ces = me->pr_CES;
        r->globvec = (LONG)me->pr_GlobVec; r->pr_stack = me->pr_StackSize; r->flags = me->pr_Flags;
        r->windowptr = (ULONG)me->pr_WindowPtr;
        r->consoletask = (ULONG)me->pr_ConsoleTask;
        r->filesystemtask = (ULONG)me->pr_FileSystemTask;
        for (i = 0; i < 31 && me->pr_Task.tc_Node.ln_Name[i]; i++)
            ;
        copy(r->name, me->pr_Task.tc_Node.ln_Name, i);
        r->type = pkt->dp_Type; r->res1 = pkt->dp_Res1; r->res2 = pkt->dp_Res2;
        copy(r->path, (const char *)path + 1, path[0] < 63 ? path[0] : 63);
        r->arg2 = pkt->dp_Arg2; r->arg3 = pkt->dp_Arg3; r->arg4 = pkt->dp_Arg4;
        r->arg5 = pkt->dp_Arg5; r->arg6 = pkt->dp_Arg6; r->arg7 = pkt->dp_Arg7;
        r->dport = (ULONG)pkt->dp_Port;
        r->replyport = (ULONG)pkt->dp_Link->mn_ReplyPort;
        r->length = pkt->dp_Link->mn_Length;
        r->msgtype = pkt->dp_Link->mn_Node.ln_Type;
        l = AttemptLockDosList(LDF_DEVICES | LDF_READ);
        r->list_read = (ULONG)l > 1;
        if ((ULONG)l > 1)
            UnLockDosList(LDF_DEVICES | LDF_READ);
        if (r->delay)
            Delay(r->delay);
        if (r->mode == MODE_FAIL) {
            Forbid();
            r->ended++;
            ReplyPkt(pkt, DOSFALSE, ERROR_NOT_A_DOS_DISK);
            return;
        }
        if (r->mode == MODE_OTHER_PORT) {
            port = CreateMsgPort();
            pkt->dp_Arg4 = (LONG)port;
        }
        if (r->mode != MODE_PER_OPEN)
            node->dn_Task = &me->pr_MsgPort;
        /* Two that start at once have both set it before either answers. */
        if (r->delay)
            Delay(5);
        r->port = port;
    } else {
        struct FileSysStartupMsg *fssm = (struct FileSysStartupMsg *)BADDR(pkt->dp_Arg2);
        env = (struct DosEnvec *)BADDR(fssm->fssm_Environ);
        if (env->de_DosType == 0x4641494C) { /* "FAIL" */
            ReplyPkt(pkt, DOSFALSE, ERROR_NOT_A_DOS_DISK);
            return;
        }
        devport = CreateMsgPort();
        io = (struct IOStdReq *)CreateIORequest(devport, sizeof(struct IOExtTD));
        if (OpenDevice((STRPTR)BADDR(fssm->fssm_Device) + 1, fssm->fssm_Unit,
                       (struct IORequest *)io, fssm->fssm_Flags)) {
            ReplyPkt(pkt, DOSFALSE, ERROR_DEVICE_NOT_MOUNTED);
            return;
        }
        node->dn_Task = port;
        if (env->de_DosType == 0x53414D45) { /* "SAME": a volume with the device's name */
            struct DosList *v = MakeDosEntry((STRPTR)BADDR(node->dn_Name) + 1, DLT_VOLUME);
            v->dol_Task = port;
            AddDosEntry(v);
        }
    }
    ReplyPkt(pkt, DOSTRUE, 0);

    while (running) {
        LONG res1 = DOSFALSE, res2 = 0;
        pkt = next(port);
        if (r) {
            r->packets++;
            r->ptype = pkt->dp_Type;
            r->pport = (ULONG)pkt->dp_Port;
            for (i = 0; i < 7; i++)
                r->pargs[i] = (&pkt->dp_Arg1)[i];
        }
        switch (pkt->dp_Type) {
        case ACTION_LATE:
            Delay(5);
            /* fall through */
        case ACTION_SUM:
            for (i = 0; i < 5; i++)
                res1 += (&pkt->dp_Arg1)[i];
            res2 = 1234;
            break;
        case ACTION_FLUSH:
            if (r && r->mode == MODE_DEAF)
                Wait(0);
            if (r && r->mode == MODE_BUSY)
                for (;;)
                    Delay(5);
            if (io) {
                /* Not at once: DOS is not to end before the answer. */
                Delay(5);
                put(io, env, 0, "flushed");
            }
            res1 = DOSTRUE;
            break;
        case ACTION_DIE:
            node->dn_Task = NULL;
            if (io) {
                put(io, env, 1, "ended");
                io->io_Command = CMD_UPDATE;
                DoIO((struct IORequest *)io);
                CloseDevice((struct IORequest *)io);
            }
            res1 = DOSTRUE;
            running = 0;
            break;
        case ACTION_IS_FILESYSTEM:
            res1 = DOSTRUE;
            break;
        default:
            res2 = ERROR_ACTION_NOT_KNOWN;
        }
        if (!running)
            Forbid(); /* its code may be unloaded once this is answered */
        if (r && !running)
            r->ended++;
        ReplyPkt(pkt, res1, res2);
    }
}

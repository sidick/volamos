/* guesthandler: a program that is the DOS handler for a FileHandle of its own
 * (issue #611), the way bebbosshd is for the streams of a command it runs.
 *
 * The main task makes a MsgPort and a FileHandle whose fh_Type is that port
 * and whose fh_Arg1 is 0x1234, starts a child process that does Write(),
 * Read(), WaitForChar(), SetMode() and Close() on the handle, and answers the
 * packets those send with ReplyPkt(), as a handler does. It prints what each
 * call returned to the child and what the handler saw.
 *
 * Built with m68k-amigaos-gcc by build_guesthandler.sh; the source is the
 * truth, the binary is committed so the tests need no toolchain.
 *
 * With the argument `self` it Write()s to the handle itself, which no one can
 * answer: volamos's deadlock report. Do not run that mode on a real system. */
#include <stdio.h>
#include <string.h>
#include <exec/types.h>
#include <exec/ports.h>
#include <dos/dos.h>
#include <dos/dosextens.h>
#include <dos/dostags.h>
#include <proto/exec.h>
#include <proto/dos.h>

#define STREAM 0x1234

static struct MsgPort *port;
static struct FileHandle *fh;
static struct Task *parent;
static struct Process *childproc;
static ULONG done_bit;

/* What the child saw. */
static LONG c_write = -9, c_read = -9, c_wait = -9, c_mode = -9, c_close = -9;
static LONG c_err = -9;
static char c_buf[16];

static void client(void)
{
    BPTR h = MKBADDR(fh);
    childproc = (struct Process *)FindTask(NULL);
    c_write = Write(h, "hello", 5);
    c_read = Read(h, c_buf, 15);
    c_err = IoErr();
    c_wait = WaitForChar(h, 1000);
    c_mode = SetMode(h, 1);
    c_close = Close(h);
    Signal(parent, 1UL << done_bit);
}

int main(int argc, char **argv)
{
    char logged[16] = "";
    LONG mode_seen = -1, arg1_bad = 0, port_bad = 0, packets = 0;
    BOOL ended = FALSE;

    parent = FindTask(NULL);
    port = CreateMsgPort();
    fh = AllocDosObject(DOS_FILEHANDLE, NULL);
    done_bit = AllocSignal(-1);
    if (!port || !fh || (LONG)done_bit < 0) { printf("setup failed\n"); return 20; }
    fh->fh_Type = port;
    fh->fh_Arg1 = STREAM;
    if (argc > 1 && !strcmp(argv[1], "self")) {
        /* The handler is the caller's own task: nothing could ever answer.
         * volamos reports the deadlock; a real system would hang, so this is
         * for volamos's own test only. */
        Write(MKBADDR(fh), "hello", 5);
        printf("not reached\n");
        return 0;
    }
    if (!CreateNewProcTags(NP_Entry, (ULONG)client, NP_Name, (ULONG)"guesthandler client",
                           NP_StackSize, 8192, TAG_DONE)) {
        printf("no child\n");
        return 20;
    }

    while (!ended) {
        struct Message *msg;
        struct DosPacket *pkt;
        LONG res1 = DOSFALSE, res2 = 0;
        WaitPort(port);
        msg = GetMsg(port);
        pkt = (struct DosPacket *)msg->mn_Node.ln_Name;
        packets++;
        /* A client is told apart by its reply port, its pr_MsgPort, as ACTION_WAIT_CHAR and
         * ACTION_SCREEN_MODE name no stream; the others carry fh_Arg1. */
        if (pkt->dp_Port != &childproc->pr_MsgPort) port_bad++;
        if ((pkt->dp_Type == ACTION_READ || pkt->dp_Type == ACTION_WRITE ||
             pkt->dp_Type == ACTION_END) && pkt->dp_Arg1 != STREAM) arg1_bad++;
        switch (pkt->dp_Type) {
        case ACTION_WRITE: {
            LONG n = pkt->dp_Arg3 < 15 ? pkt->dp_Arg3 : 15;
            memcpy(logged, (char *)pkt->dp_Arg2, n);
            logged[n] = 0;
            res1 = pkt->dp_Arg3;
            break;
        }
        case ACTION_READ:
            memcpy((char *)pkt->dp_Arg2, "ABCDEFG", 7);
            res1 = 7;
            break;
        case ACTION_WAIT_CHAR:
            res1 = DOSTRUE;
            break;
        case ACTION_SCREEN_MODE:
            mode_seen = pkt->dp_Arg1;
            res1 = DOSTRUE;
            break;
        case ACTION_END:
            res1 = DOSTRUE;
            ended = TRUE;
            break;
        default:
            res1 = DOSFALSE;
            res2 = ERROR_ACTION_NOT_KNOWN;
        }
        ReplyPkt(pkt, res1, res2);
    }
    Wait(1UL << done_bit);

    c_buf[c_read > 0 && c_read < 16 ? c_read : 0] = 0;
    printf("child: Write=%ld Read=%ld \"%s\" WaitForChar=%ld SetMode=%ld Close=%ld\n",
           c_write, c_read, c_buf, c_wait, c_mode, c_close);
    printf("handler: %ld packets, wrote \"%s\", mode %ld, stream ok=%s, sender ok=%s\n",
           packets, logged, mode_seen, arg1_bad ? "no" : "yes", port_bad ? "no" : "yes");
    FreeSignal(done_bit);
    FreeDosObject(DOS_FILEHANDLE, fh);
    DeleteMsgPort(port);
    return 0;
}

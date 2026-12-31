/* recordpackets: ACTION_FLUSH, ACTION_LOCK_RECORD and ACTION_FREE_RECORD sent to
 * the handler of an open file by the program itself, with DoPkt() and with
 * PutMsg() (issue #554). It makes the file "records" in the directory that is its
 * argument, and deletes it. */
#include <stdio.h>
#include <dos/dosextens.h>
#include <dos/dostags.h>
#include <dos/record.h>
#include <proto/dos.h>
#include <proto/exec.h>

static struct FileHandle *handle(BPTR file)
{
    return (struct FileHandle *)BADDR(file);
}

static struct StandardPacket packet;
static struct MsgPort *port;

/* Sends a packet by PutMsg() and does not wait. */
static void send(BPTR file, LONG type, LONG a2, LONG a3, LONG a4, LONG a5)
{
    packet.sp_Msg.mn_Node.ln_Name = (char *)&packet.sp_Pkt;
    packet.sp_Pkt.dp_Link = &packet.sp_Msg;
    packet.sp_Pkt.dp_Port = port;
    packet.sp_Pkt.dp_Type = type;
    packet.sp_Pkt.dp_Arg1 = handle(file)->fh_Arg1;
    packet.sp_Pkt.dp_Arg2 = a2;
    packet.sp_Pkt.dp_Arg3 = a3;
    packet.sp_Pkt.dp_Arg4 = a4;
    packet.sp_Pkt.dp_Arg5 = a5;
    PutMsg(handle(file)->fh_Type, &packet.sp_Msg);
}

static LONG answer(LONG *res2)
{
    WaitPort(port);
    GetMsg(port);
    *res2 = packet.sp_Pkt.dp_Res2;
    return packet.sp_Pkt.dp_Res1;
}

/* The answer to a packet that had to wait, and how long that took. */
static void waited(const char *what, struct DateStamp *since)
{
    struct DateStamp now;
    LONG error, ticks, result = answer(&error);
    DateStamp(&now);
    ticks = (now.ds_Minute - since->ds_Minute) * 3000 + now.ds_Tick - since->ds_Tick;
    printf("%s: %s %ld, %s\n", what, result ? "yes" : "no", result ? 0 : error,
           ticks < 45 ? "at once" : ticks < 200 ? "after a second" : "late");
}

#define PKT(file, type, a2, a3, a4, a5)                                                      \
    (result = DoPkt(handle(file)->fh_Type, type, handle(file)->fh_Arg1, a2, a3, a4, a5),     \
     error = IoErr(), printf("DoPkt %s(%s, %s, %s, %s, %s): %s", #type, #file, #a2, #a3, #a4, \
                             #a5, result ? "yes" : "no"),                                    \
     printf(result ? "\n" : " %ld\n", error))
#define MSG(file, type, a2, a3, a4, a5)                                                       \
    (send(file, type, a2, a3, a4, a5), result = answer(&error),                                       \
     printf("PutMsg %s(%s, %s, %s, %s, %s): %s", #type, #file, #a2, #a3, #a4, #a5,            \
            result ? "yes" : "no"),                                                           \
     printf(result ? "\n" : " %ld\n", error))

static BPTR other;

/* A process that sends a packet, whose answer is for main(), and ends. */
static void child(void)
{
    send(other, ACTION_LOCK_RECORD, 0, 4, REC_EXCLUSIVE, 500);
}

int main(int argc, char **argv)
{
    BPTR dir = Lock((STRPTR)argv[1], SHARED_LOCK), old = CurrentDir(dir), one, two;
    struct DateStamp before, after;
    LONG result, error, ticks;

    port = CreateMsgPort();
    one = Open("records", MODE_NEWFILE);
    Write(one, "abcdefgh", 8);
    Close(one);
    one = Open("records", MODE_READWRITE);
    two = Open("records", MODE_READWRITE);

    result = DoPkt(handle(one)->fh_Type, ACTION_FLUSH, 0, 0, 0, 0, 0);
    printf("ACTION_FLUSH: %ld %ld\n", result, IoErr());

    PKT(one, ACTION_LOCK_RECORD, 0, 4, REC_EXCLUSIVE, 0);
    PKT(two, ACTION_LOCK_RECORD, 2, 4, REC_SHARED_IMMED, 100);
    PKT(two, ACTION_LOCK_RECORD, 2, 4, REC_SHARED, 0);
    DateStamp(&before);
    PKT(two, ACTION_LOCK_RECORD, 2, 4, REC_SHARED, 25);
    MSG(two, ACTION_LOCK_RECORD, 2, 4, REC_SHARED, 25);
    DateStamp(&after);
    ticks = (after.ds_Minute - before.ds_Minute) * 3000 + after.ds_Tick - before.ds_Tick;
    printf("waited %s\n", ticks >= 45 && ticks < 200 ? "a second" : "another time");
    printf("LockRecord knows of it: %s\n",
           LockRecord(two, 0, 1, REC_EXCLUSIVE, 0) ? "no" : "yes");
    PKT(two, ACTION_LOCK_RECORD, 4, 4, REC_EXCLUSIVE, 0);
    PKT(two, ACTION_FREE_RECORD, 0, 4, 0, 0);
    PKT(one, ACTION_FREE_RECORD, 0, 4, 0, 0);
    PKT(one, ACTION_FREE_RECORD, 0, 4, 0, 0);
    MSG(two, ACTION_LOCK_RECORD, 0, 2, REC_SHARED_IMMED, 0);
    MSG(two, ACTION_FREE_RECORD, 0, 2, 0, 0);
    printf("UnLockRecord of one from a packet: %s\n", UnLockRecord(two, 4, 4) ? "yes" : "no");

    /* The program goes on while a packet waits. */
    LockRecord(one, 0, 4, REC_EXCLUSIVE, 0);
    DateStamp(&before);
    send(two, ACTION_LOCK_RECORD, 0, 4, REC_EXCLUSIVE, 500);
    Delay(5);
    printf("answered while it is locked: %s\n", GetMsg(port) ? "yes" : "no");
    UnLockRecord(one, 0, 4);
    waited("once it is unlocked", &before);
    UnLockRecord(two, 0, 4);
    LockRecord(one, 0, 4, REC_EXCLUSIVE, 0);
    DateStamp(&before);
    other = two;
    CreateNewProcTags(NP_Entry, (ULONG)child, TAG_DONE);
    Delay(10);
    UnLockRecord(one, 0, 4);
    waited("sent by a process that has ended", &before);
    printf("and it is locked: %s\n", LockRecord(one, 0, 4, REC_SHARED, 0) ? "no" : "yes");
    DateStamp(&before);
    send(one, ACTION_LOCK_RECORD, 0, 4, REC_SHARED, 50);
    waited("never unlocked", &before);
    UnLockRecord(two, 0, 4);
    LockRecord(one, 0, 4, REC_EXCLUSIVE, 0);
    DateStamp(&before);
    send(two, ACTION_LOCK_RECORD, 0, 4, REC_SHARED, 50);
    Close(one);
    waited("once the other file is closed", &before);
    UnLockRecord(two, 0, 4);

    Close(two);
    DeleteMsgPort(port);
    DeleteFile("records");
    UnLock(CurrentDir(old));
    return 0;
}

/* recordpackets: ACTION_FLUSH, ACTION_LOCK_RECORD and ACTION_FREE_RECORD sent to
 * the handler of an open file by the program itself, with DoPkt() and with
 * PutMsg() (issue #554). It makes the file "records" in the directory that is its
 * argument, and deletes it. */
#include <stdio.h>
#include <dos/dosextens.h>
#include <dos/record.h>
#include <proto/dos.h>
#include <proto/exec.h>

static struct FileHandle *handle(BPTR file)
{
    return (struct FileHandle *)BADDR(file);
}

/* A packet by PutMsg(). */
static LONG sent(BPTR file, LONG type, LONG a2, LONG a3, LONG a4, LONG a5, LONG *res2)
{
    static struct StandardPacket packet;
    struct MsgPort *port = CreateMsgPort();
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
    WaitPort(port);
    GetMsg(port);
    DeleteMsgPort(port);
    *res2 = packet.sp_Pkt.dp_Res2;
    return packet.sp_Pkt.dp_Res1;
}

#define PKT(file, type, a2, a3, a4, a5)                                                      \
    (result = DoPkt(handle(file)->fh_Type, type, handle(file)->fh_Arg1, a2, a3, a4, a5),     \
     error = IoErr(), printf("DoPkt %s(%s, %s, %s, %s, %s): %s", #type, #file, #a2, #a3, #a4, \
                             #a5, result ? "yes" : "no"),                                    \
     printf(result ? "\n" : " %ld\n", error))
#define MSG(file, type, a2, a3, a4, a5)                                                       \
    (result = sent(file, type, a2, a3, a4, a5, &error),                                       \
     printf("PutMsg %s(%s, %s, %s, %s, %s): %s", #type, #file, #a2, #a3, #a4, #a5,            \
            result ? "yes" : "no"),                                                           \
     printf(result ? "\n" : " %ld\n", error))

int main(int argc, char **argv)
{
    BPTR dir = Lock((STRPTR)argv[1], SHARED_LOCK), old = CurrentDir(dir), one, two;
    struct DateStamp before, after;
    LONG result, error, ticks;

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

    Close(one);
    Close(two);
    DeleteFile("records");
    UnLock(CurrentDir(old));
    return 0;
}

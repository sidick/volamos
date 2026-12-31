/*
 * Which commands a disk device takes:
 *
 *   diskcommands scsi.device 0
 *
 * Reads the disk's first block and then sends one request of each command, with
 * arguments that change nothing on the disk (a write is of what was read), and
 * prints io_Error and io_Actual. The 64-bit reads are sent once more for 4 GiB
 * further on: a driver that ignores the high longword gives the first block
 * again. Last is the list that NSCMD_DEVICEQUERY has. Commands that keep a
 * request or stop the unit are left out. Only for a disk that may be written to.
 */
#include <exec/types.h>
#include <exec/memory.h>
#include <devices/trackdisk.h>
#include <devices/scsidisk.h>
#include <devices/newstyle.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define BLOCK 512

enum { NOTHING, READ, WRITE, SEEK, GEOMETRY, SCSI, QUERY };

static const struct {
    const char *name;
    UWORD command;
    UBYTE kind, wide;
} commands[] = {
    { "CMD_INVALID", 0, NOTHING, 0 },
    { "CMD_READ", CMD_READ, READ, 0 },
    { "CMD_WRITE", CMD_WRITE, WRITE, 0 },
    { "CMD_UPDATE", CMD_UPDATE, NOTHING, 0 },
    { "CMD_CLEAR", CMD_CLEAR, NOTHING, 0 },
    { "TD_MOTOR", TD_MOTOR, NOTHING, 0 },
    { "TD_SEEK", TD_SEEK, SEEK, 0 },
    { "TD_FORMAT", TD_FORMAT, WRITE, 0 },
    { "TD_CHANGENUM", TD_CHANGENUM, NOTHING, 0 },
    { "TD_CHANGESTATE", TD_CHANGESTATE, NOTHING, 0 },
    { "TD_PROTSTATUS", TD_PROTSTATUS, NOTHING, 0 },
    { "TD_GETDRIVETYPE", TD_GETDRIVETYPE, NOTHING, 0 },
    { "TD_GETNUMTRACKS", TD_GETNUMTRACKS, NOTHING, 0 },
    { "TD_GETGEOMETRY", TD_GETGEOMETRY, GEOMETRY, 0 },
    { "TD_READ64", 24, READ, 1 },
    { "TD_WRITE64", 25, WRITE, 1 },
    { "TD_SEEK64", 26, SEEK, 1 },
    { "TD_FORMAT64", 27, WRITE, 1 },
    { "HD_SCSICMD", HD_SCSICMD, SCSI, 0 },
    { "ETD_READ", ETD_READ, READ, 0 },
    { "ETD_WRITE", ETD_WRITE, WRITE, 0 },
    { "ETD_UPDATE", ETD_UPDATE, NOTHING, 0 },
    { "ETD_CLEAR", ETD_CLEAR, NOTHING, 0 },
    { "ETD_MOTOR", ETD_MOTOR, NOTHING, 0 },
    { "ETD_SEEK", ETD_SEEK, SEEK, 0 },
    { "ETD_FORMAT", ETD_FORMAT, WRITE, 0 },
    { "NSCMD_DEVICEQUERY", 0x4000, QUERY, 0 },
    { "NSCMD_TD_READ64", 0xc000, READ, 1 },
    { "NSCMD_TD_WRITE64", 0xc001, WRITE, 1 },
    { "NSCMD_TD_SEEK64", 0xc002, SEEK, 1 },
    { "NSCMD_TD_FORMAT64", 0xc003, WRITE, 1 },
    { "NSCMD_ETD_READ64", 0xe000, READ, 1 },
    { "NSCMD_ETD_WRITE64", 0xe001, WRITE, 1 },
    { "NSCMD_ETD_SEEK64", 0xe002, SEEK, 1 },
    { "NSCMD_ETD_FORMAT64", 0xe003, WRITE, 1 },
};

/* struct NSDeviceQueryResult */
static struct {
    ULONG format, size;
    UWORD type, subtype;
    const UWORD *commands;
} answer;

static struct DriveGeometry geometry;
static struct SCSICmd scsi;
static UBYTE inquiry[6] = { 0x12, 0, 0, 0, 36, 0 };
static UBYTE *first, *buffer;
static struct IOExtTD *io;

static LONG send(UWORD command, int kind, ULONG high)
{
    struct IOStdReq *req = &io->iotd_Req;

    req->io_Command = command;
    req->io_Flags = 0;
    req->io_Error = 0;
    req->io_Actual = high;
    req->io_Offset = 0;
    req->io_Length = 0;
    req->io_Data = NULL;
    io->iotd_Count = ~0UL;
    io->iotd_SecLabel = 0;
    switch (kind) {
    case READ:
        memset(buffer, 0x55, BLOCK);
        req->io_Data = buffer;
        req->io_Length = BLOCK;
        break;
    case WRITE:
        req->io_Data = first;
        req->io_Length = BLOCK;
        break;
    case GEOMETRY:
        req->io_Data = &geometry;
        req->io_Length = sizeof(geometry);
        break;
    case SCSI:
        memset(&scsi, 0, sizeof(scsi));
        scsi.scsi_Data = (UWORD *)buffer;
        scsi.scsi_Length = 36;
        scsi.scsi_Command = inquiry;
        scsi.scsi_CmdLength = sizeof(inquiry);
        scsi.scsi_Flags = SCSIF_READ;
        req->io_Data = &scsi;
        req->io_Length = sizeof(scsi);
        break;
    case QUERY:
        memset(&answer, 0, sizeof(answer));
        req->io_Data = &answer;
        req->io_Length = sizeof(answer);
        break;
    }
    return DoIO((struct IORequest *)io);
}

static void show(const char *name, LONG error)
{
    printf("%s: %ld", name, error);
    if (!error)
        printf(", actual %lu", io->iotd_Req.io_Actual);
}

int main(int argc, char **argv)
{
    struct MsgPort *port = CreateMsgPort();
    LONG error;
    int i;

    io = (struct IOExtTD *)CreateIORequest(port, sizeof(*io));
    first = AllocMem(BLOCK, MEMF_PUBLIC | MEMF_CLEAR);
    buffer = AllocMem(BLOCK, MEMF_PUBLIC | MEMF_CLEAR);
    if (argc < 3 || !io || !first || !buffer)
        return 20;
    error = OpenDevice(argv[1], atoi(argv[2]), (struct IORequest *)io, 0);
    if (error) {
        printf("OpenDevice: %ld\n", error);
        return 10;
    }
    error = send(CMD_READ, READ, 0);
    if (error) {
        printf("can't read the disk: %ld\n", error);
        return 10;
    }
    CopyMem(buffer, first, BLOCK);
    for (i = 0; i < (int)(sizeof(commands) / sizeof(commands[0])); i++) {
        show(commands[i].name, send(commands[i].command, commands[i].kind, 0));
        if (commands[i].kind == READ && !io->iotd_Req.io_Error)
            printf(memcmp(buffer, first, BLOCK) ? ", other data" : ", the first block");
        printf("\n");
        if (commands[i].kind == READ && commands[i].wide) {
            error = send(commands[i].command, READ, 1);
            printf("  at 4 GiB");
            show("", error);
            if (!memcmp(buffer, first, BLOCK))
                printf(", the first block again");
            printf("\n");
        }
        fflush(stdout);
    }
    if (!send(0x4000, QUERY, 0) && answer.commands) {
        printf("type %u, list", answer.type);
        for (i = 0; answer.commands[i]; i++)
            printf(" %x", answer.commands[i]);
        printf("\n");
    }
    CloseDevice((struct IORequest *)io);
    return 0;
}

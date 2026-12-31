/* What testhandler tells handlerstart about how it was started: the client
 * puts the address of one of these in dol_Startup. */
#include <exec/types.h>
#include <exec/ports.h>
#define REPORT_MAGIC 0x48545354UL /* 'HTST' */

/* How the handler is to answer its startup packet. */
#define MODE_FILESYSTEM 0 /* sets dol_Task, as a filesystem does */
#define MODE_PER_OPEN 1   /* leaves dol_Task alone, as CON: does */
#define MODE_FAIL 2       /* refuses to start */
#define MODE_OTHER_PORT 3 /* gives one port in dp_Arg4 and another in dol_Task */

#define MODE_BUSY 5       /* one that never stops, and answers nothing then */
#define MODE_DEAF 4       /* a filesystem that does not answer ACTION_FLUSH */

/* Packet types of its own. */
#define ACTION_SUM 5000  /* res1 = arg1 + .. + arg5, res2 = 1234 */
#define ACTION_LATE 5001 /* the same, after a Delay(5) */

struct Report {
    ULONG magic, mode;
    LONG delay; /* ticks to Delay() before answering the startup packet */
    ULONG starts, packets, ended;
    /* The process. */
    ULONG a0, d0, d1;
    LONG pri, stack, cli, curdir, homedir, tasknum, seglist0;
    LONG cis, cos, ces, globvec, pr_stack, flags;
    ULONG windowptr, consoletask, filesystemtask;
    char name[32];
    /* The startup packet. */
    LONG type, res1, res2, arg3, arg4, arg5, arg6, arg7;
    ULONG arg2, dport, replyport;
    WORD length;
    UBYTE msgtype;
    char path[64];
    LONG list_read; /* AttemptLockDosList() during startup */
    LONG own_port;
    struct MsgPort *port;
    /* The last packet. */
    LONG ptype;
    ULONG pport;
    LONG pargs[7];
};

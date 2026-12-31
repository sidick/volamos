/* What packetcalls and dircalls share: a record of the packets their handler
 * took, printed after the call that sent them. */
#include <stdio.h>
#include <string.h>
#include <exec/memory.h>
#include <dos/dosextens.h>
#include <dos/dostags.h>
#include <dos/filehandler.h>
#include <dos/notify.h>
#include <dos/record.h>
#include <proto/exec.h>
#include <proto/dos.h>

#define ACTION_QUIT 5000

struct Entry {
    LONG type;
    char text[120];
};
static struct Entry entries[64];
static volatile LONG count;
static struct MsgPort *volatile port;
static const char *buffer; /* the client's, for Read() and Write() */

static struct {
    LONG type;
    const char *name;
    const char *args; /* l lock, h handle, f file number, s name, c C string, n number, b buffer,
                       * t what a link is to, d date, q NotifyRequest, - not shown */
} kinds[] = {
    {ACTION_LOCATE_OBJECT, "LOCATE_OBJECT", "lsn"},
    {ACTION_FREE_LOCK, "FREE_LOCK", "l"},
    {ACTION_DELETE_OBJECT, "DELETE_OBJECT", "ls"},
    {ACTION_RENAME_OBJECT, "RENAME_OBJECT", "lsls"},
    {ACTION_COPY_DIR, "COPY_DIR", "l"},
    {ACTION_SET_PROTECT, "SET_PROTECT", "nlsn"},
    {ACTION_CREATE_DIR, "CREATE_DIR", "ls"},
    {ACTION_EXAMINE_OBJECT, "EXAMINE_OBJECT", "l-"},
    {ACTION_EXAMINE_NEXT, "EXAMINE_NEXT", "l-"},
    {ACTION_SET_COMMENT, "SET_COMMENT", "nlss"},
    {ACTION_PARENT, "PARENT", "l"},
    {ACTION_SET_DATE, "SET_DATE", "nlsd"},
    {ACTION_SET_OWNER, "SET_OWNER", "nlsn"},
    {ACTION_SAME_LOCK, "SAME_LOCK", "ll"},
    {ACTION_READ, "READ", "fbn"},
    {ACTION_WRITE, "WRITE", "fbn"},
    {ACTION_FINDUPDATE, "FINDUPDATE", "hls"},
    {ACTION_FINDINPUT, "FINDINPUT", "hls"},
    {ACTION_FINDOUTPUT, "FINDOUTPUT", "hls"},
    {ACTION_END, "END", "f"},
    {ACTION_SEEK, "SEEK", "fnn"},
    {ACTION_SET_FILE_SIZE, "SET_FILE_SIZE", "fnn"},
    {ACTION_FH_FROM_LOCK, "FH_FROM_LOCK", "hl"},
    {ACTION_IS_FILESYSTEM, "IS_FILESYSTEM", ""},
    {ACTION_CHANGE_MODE, "CHANGE_MODE", "n-n"},
    {ACTION_COPY_DIR_FH, "COPY_DIR_FH", "f"},
    {ACTION_PARENT_FH, "PARENT_FH", "f"},
    {ACTION_EXAMINE_FH, "EXAMINE_FH", "f-"},
    {ACTION_RENAME_DISK, "RENAME_DISK", "s"},
    {ACTION_MORE_CACHE, "MORE_CACHE", "n"},
    {ACTION_INFO, "INFO", "l-"},
    {ACTION_INHIBIT, "INHIBIT", "n"},
    {ACTION_FORMAT, "FORMAT", "sn"},
    {ACTION_MAKE_LINK, "MAKE_LINK", "lstn"},
    {ACTION_READ_LINK, "READ_LINK", "lc-n"},
    {ACTION_EXAMINE_ALL, "EXAMINE_ALL", "l-nn-"},
    {ACTION_EXAMINE_ALL_END, "EXAMINE_ALL_END", "l-nn-"},
    {ACTION_LOCK_RECORD, "LOCK_RECORD", "fnnnn"},
    {ACTION_FREE_RECORD, "FREE_RECORD", "fnn"},
    {ACTION_ADD_NOTIFY, "ADD_NOTIFY", "q"},
    {ACTION_REMOVE_NOTIFY, "REMOVE_NOTIFY", "q"},
    {0, NULL, NULL}};

static char *put(char *to, const char *text)
{
    while (*text)
        *to++ = *text++;
    *to = 0;
    return to;
}

static char *put_number(char *to, LONG n)
{
    char digits[12];
    LONG i = 0;
    ULONG u = n < 0 ? -n : n;
    if (n < 0)
        *to++ = '-';
    do
        digits[i++] = '0' + u % 10;
    while ((u /= 10) != 0);
    while (i)
        *to++ = digits[--i];
    *to = 0;
    return to;
}

static void name_of(char *to, LONG bstr)
{
    const UBYTE *b = (const UBYTE *)BADDR(bstr);
    LONG n = b[0] > 40 ? 40 : b[0];
    memcpy(to, b + 1, n);
    to[n] = 0;
}

/* Whether this is the date both programs set. */
static LONG is_date(const LONG *at)
{
    return !((LONG)at & 1) && TypeOfMem((APTR)at) && at[0] == 1 && at[1] == 2 && at[2] == 3;
}

static void log_packet(struct DosPacket *p)
{
    struct Entry *e = &entries[count < 63 ? count : 63];
    const LONG *arg = &p->dp_Arg1;
    char name[48], *to = e->text;
    const char *a;
    LONG i;
    for (i = 0; kinds[i].name && kinds[i].type != p->dp_Type; i++)
        ;
    if (!kinds[i].name) {
        to = put_number(put(to, "packet "), p->dp_Type);
        a = "nnnn";
    } else {
        to = put(to, kinds[i].name);
        a = kinds[i].args;
    }
    for (; *a; a++, arg++) {
        *to++ = ' ';
        *to = 0;
        switch (*a) {
        case 'l':
            to = *arg ? put_number(put(to, "lock"), ((struct FileLock *)BADDR(*arg))->fl_Key)
                      : put(to, "nolock");
            break;
        case 'h':
            to = put(to, ((struct FileHandle *)BADDR(*arg))->fh_Type == port ? "handle, port set,"
                                                                             : "handle");
            break;
        case 'f':
            to = put_number(put(to, "file"), *arg);
            break;
        case 's':
            name_of(name, *arg);
            to = put(put(put(to, "'"), name), "'");
            break;
        case 'c':
            to = put(put(put(to, "'"), (const char *)*arg), "'");
            break;
        case 't':
            if (p->dp_Arg4)
                to = put(put(put(to, "'"), (const char *)*arg), "'");
            else
                to = put_number(put(to, "lock"), ((struct FileLock *)BADDR(*arg))->fl_Key);
            break;
        case 'n':
            to = put_number(to, *arg);
            break;
        case 'd':
            to = put(to, is_date((const LONG *)*arg)          ? "date"
                         : is_date((const LONG *)BADDR(*arg)) ? "date as a BPTR"
                                                              : "no date");
            break;
        case 'q': {
            const struct NotifyRequest *r = (const struct NotifyRequest *)*arg;
            to = put(put(put(to, "'"), r->nr_FullName ? (const char *)r->nr_FullName : "-"), "'");
            if (r->nr_Handler == port)
                to = put(to, ", handler set");
            break;
        }
        case 'b':
            to = put(to, (const char *)*arg == buffer ? "the buffer" : "another buffer");
            break;
        default:
            to = put(to, "-");
        }
    }
    count++;
}

/* Prints a call, then the packets it took. */
static LONG show(const char *call, LONG result, LONG err, LONG as)
{
    LONG i;
    printf("%s: ", call);
    if (as == 'l' && result)
        printf("lock%ld", ((struct FileLock *)BADDR(result))->fl_Key);
    else if (as == 'p' && result)
        printf("yes");
    else
        printf("%ld", result);
    printf(", IoErr %ld\n", err);
    for (i = 0; i < count; i++)
        printf("  %s\n", entries[i].text);
    fflush(stdout);
    count = 0;
    return result;
}
/* `call` with IoErr() 77 before it. */
#define DO(call, as) \
    (SetIoErr(77), result = (LONG)(call), error = IoErr(), show(#call, result, error, as))

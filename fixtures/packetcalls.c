/* packetcalls: which packets dos.library sends to a handler for the file
 * calls, and what it makes of the answers (issue #115).
 *
 * The program is the handler too: a process of its own answers at the port of
 * a device "HtDev" and a volume "HtVol" that main() puts on the device list. It
 * has no files. Whatever is asked for is there, unless its name has "none" in
 * it; each lock has a number, given out in order, so that the log can say which
 * one a packet was about. main() prints each call, its result, IoErr() (77 if
 * the call left it alone), and the packets it took.
 *
 * Built with m68k-amigaos-gcc by build_testhandler.sh. The output on a real
 * Kickstart 3.1 is what tests/handler_files_e2e.rs expects. */
#include <stdio.h>
#include <string.h>
#include <exec/memory.h>
#include <dos/dosextens.h>
#include <dos/dostags.h>
#include <dos/filehandler.h>
#include <proto/exec.h>
#include <proto/dos.h>

#define ACTION_QUIT 5000

struct Entry {
    LONG type;
    char text[120];
};
static struct Entry entries[16];
static volatile LONG count;
static struct MsgPort *volatile port;
static struct DosList *volume;
static struct FileLock locks[64] __attribute__((aligned(4)));
static LONG lock_count, file_count, next_entry;
static volatile LONG stuck; /* END and FREE_LOCK fail */
static volatile LONG child_done;
static const char *buffer; /* the client's, for Read() and Write() */

static struct {
    LONG type;
    const char *name;
    const char *args; /* l lock, h handle, f file number, s name, n number, b buffer, - not shown */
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
    {ACTION_SET_DATE, "SET_DATE", "nls-"},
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

static void log_packet(struct DosPacket *p)
{
    struct Entry *e = &entries[count < 15 ? count : 15];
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
        case 'n':
            to = put_number(to, *arg);
            break;
        case 'b':
            to = put(to, (const char *)*arg == buffer ? "the buffer" : "another buffer");
            break;
        default:
            to = put(to, "-");
        }
    }
    count++;
}

static LONG new_lock(LONG access)
{
    struct FileLock *l = &locks[lock_count++ & 63];
    l->fl_Key = lock_count;
    l->fl_Access = access;
    l->fl_Task = port;
    l->fl_Volume = MKBADDR(volume);
    return MKBADDR(l);
}

static LONG has(LONG bstr, const char *what)
{
    char name[48];
    name_of(name, bstr);
    return strstr(name, what) != NULL;
}

static void fill(struct FileInfoBlock *fib, const char *name, LONG key)
{
    fib->fib_DiskKey = key;
    fib->fib_DirEntryType = fib->fib_EntryType = key == 1 ? 2 : -3;
    fib->fib_FileName[0] = strlen(name);
    memcpy(fib->fib_FileName + 1, name, strlen(name));
    fib->fib_Size = 1000 + key;
    fib->fib_NumBlocks = key;
    fib->fib_Protection = 5;
    fib->fib_Comment[0] = 4;
    memcpy(fib->fib_Comment + 1, "note", 4);
}

static void serve(void)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    LONG running = 1;
    port = &me->pr_MsgPort;
    while (running) {
        struct DosPacket *p;
        LONG res1 = DOSTRUE, res2 = 0;
        WaitPort((struct MsgPort *)port);
        p = (struct DosPacket *)GetMsg((struct MsgPort *)port)->mn_Node.ln_Name;
        if (p->dp_Type != ACTION_QUIT)
            log_packet(p);
        switch (p->dp_Type) {
        case ACTION_QUIT:
            running = 0;
            break;
        case ACTION_LOCATE_OBJECT:
        case ACTION_CREATE_DIR:
            if (has(p->dp_Arg2, "none")) {
                res1 = 0;
                res2 = ERROR_OBJECT_NOT_FOUND;
            } else
                res1 = new_lock(p->dp_Type == ACTION_CREATE_DIR ? EXCLUSIVE_LOCK : p->dp_Arg3);
            break;
        case ACTION_COPY_DIR:
        case ACTION_COPY_DIR_FH:
        case ACTION_PARENT_FH:
            res1 = new_lock(SHARED_LOCK);
            break;
        case ACTION_PARENT:
            /* The first lock is the root. */
            res1 = p->dp_Arg1 && ((struct FileLock *)BADDR(p->dp_Arg1))->fl_Key != 1
                       ? new_lock(SHARED_LOCK)
                       : 0;
            break;
        case ACTION_DELETE_OBJECT:
        case ACTION_RENAME_OBJECT:
            if (has(p->dp_Arg2, "none")) {
                res1 = 0;
                res2 = ERROR_OBJECT_NOT_FOUND;
            }
            break;
        case ACTION_SET_PROTECT:
        case ACTION_SET_COMMENT:
        case ACTION_SET_DATE:
        case ACTION_SET_OWNER:
            if (has(p->dp_Arg3, "none")) {
                res1 = 0;
                res2 = ERROR_OBJECT_NOT_FOUND;
            }
            break;
        case ACTION_SAME_LOCK:
            res1 = p->dp_Arg1 == p->dp_Arg2 ? DOSTRUE : DOSFALSE;
            if (((struct FileLock *)BADDR(p->dp_Arg2))->fl_Access == 0) {
                res1 = 0;
                res2 = ERROR_ACTION_NOT_KNOWN;
            }
            break;
        case ACTION_EXAMINE_OBJECT:
            next_entry = 0;
            fill((struct FileInfoBlock *)BADDR(p->dp_Arg2), "object", 1);
            break;
        case ACTION_EXAMINE_FH:
            fill((struct FileInfoBlock *)BADDR(p->dp_Arg2), "open file", 9);
            break;
        case ACTION_EXAMINE_NEXT:
            if (next_entry == 2) {
                res1 = 0;
                res2 = ERROR_NO_MORE_ENTRIES;
            } else {
                next_entry++;
                fill((struct FileInfoBlock *)BADDR(p->dp_Arg2),
                     next_entry == 1 ? "first" : "second", next_entry + 1);
            }
            break;
        case ACTION_FINDINPUT:
        case ACTION_FINDOUTPUT:
        case ACTION_FINDUPDATE:
            if (has(p->dp_Arg3, "none")) {
                res1 = 0;
                res2 = ERROR_OBJECT_NOT_FOUND;
                break;
            }
            /* fall through */
        case ACTION_FH_FROM_LOCK:
            ((struct FileHandle *)BADDR(p->dp_Arg1))->fh_Arg1 = ++file_count;
            if (p->dp_Type != ACTION_FH_FROM_LOCK && has(p->dp_Arg3, "nil"))
                ((struct FileHandle *)BADDR(p->dp_Arg1))->fh_Type = NULL;
            break;
        case ACTION_READ:
            res1 = p->dp_Arg3 > 5 ? 5 : p->dp_Arg3;
            if (p->dp_Arg3 == 99) {
                res1 = -1;
                res2 = ERROR_READ_PROTECTED;
            } else
                memcpy((char *)p->dp_Arg2, "hello", res1);
            break;
        case ACTION_WRITE:
            res1 = p->dp_Arg3;
            if (p->dp_Arg3 == 99) {
                res1 = -1;
                res2 = ERROR_WRITE_PROTECTED; /* one with no requester */
            }
            break;
        case ACTION_SEEK:
        case ACTION_SET_FILE_SIZE:
            res1 = p->dp_Arg2 == 99 ? -1 : 42;
            res2 = p->dp_Arg2 == 99 ? ERROR_SEEK_ERROR : 0;
            break;
        case ACTION_END:
            if (stuck) {
                res1 = 0;
                res2 = ERROR_OBJECT_IN_USE;
            }
            break;
        case ACTION_FREE_LOCK:
            if (stuck) {
                res1 = 0;
                res2 = ERROR_OBJECT_IN_USE;
            }
            break;
        case ACTION_IS_FILESYSTEM:
        case ACTION_CHANGE_MODE:
            break;
        default:
            res1 = 0;
            res2 = ERROR_ACTION_NOT_KNOWN;
        }
        if (!running)
            Forbid();
        ReplyPkt(p, res1, res2);
    }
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

static void show_fib(struct FileInfoBlock *fib)
{
    printf("  '%s' '%s' type %ld size %ld key %ld\n", fib->fib_FileName, fib->fib_Comment,
           fib->fib_DirEntryType, fib->fib_Size, fib->fib_DiskKey);
}

/* A process started while the current directory is the handler's. */
static void child(void)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    Lock("child", SHARED_LOCK);
    child_done = me->pr_CurrentDir ? ((struct FileLock *)BADDR(me->pr_CurrentDir))->fl_Key : -1;
}

int main(void)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    struct DosList *dev = MakeDosEntry("HtDev", DLT_DEVICE);
    struct FileInfoBlock *fib = AllocDosObject(DOS_FIB, NULL);
    static struct DateStamp when = {1, 2, 3};
    static char buf[100];
    struct DevProc *dp;
    struct FileHandle *handle;
    BPTR a, b, c, mode, root, host, old, f;
    LONG result, error;

    buffer = buf;
    me->pr_WindowPtr = (APTR)-1;
    volume = MakeDosEntry("HtVol", DLT_VOLUME);
    CreateNewProcTags(NP_Entry, (ULONG)serve, NP_StackSize, 8000, NP_Priority, 5, NP_Name,
                      (ULONG)"packetcalls handler", TAG_DONE);
    while (!port)
        Delay(1);
    dev->dol_Task = volume->dol_Task = (struct MsgPort *)port;
    AddDosEntry(dev);
    AddDosEntry(volume);

    /* Locks. */
    root = DO(Lock("HTDEV:", SHARED_LOCK), 'l');
    a = DO(Lock("htdev:dir/a", SHARED_LOCK), 'l');
    b = DO(Lock("HTVOL:b", EXCLUSIVE_LOCK), 'l');
    DO(Lock("HTDEV:none", SHARED_LOCK), 'l');
    mode = DO(Lock("HTDEV:mode", 0), 'l');
    c = DO(DupLock(a), 'l');
    DO(DupLock(0), 'l');
    DO((UnLock(c), 0), 0);
    DO((UnLock(0), 0), 0);
    DO(ParentDir(a), 'l');
    DO(ParentDir(root), 'l');
    DO(SameLock(a, a), 0);
    DO(SameLock(a, b), 0);
    DO(SameLock(a, mode), 0);
    host = Lock("SYS:", SHARED_LOCK);
    DO(SameLock(a, host), 0);
    DO(SameLock(a, 0), 0);
    DO(SameDevice(a, b), 0);
    DO(SameDevice(a, host), 0);
    DO(ChangeMode(CHANGE_LOCK, b, SHARED_LOCK), 0);

    /* Entries. */
    DO(Examine(a, fib), 0);
    show_fib(fib);
    DO(ExNext(a, fib), 0);
    show_fib(fib);
    DO(ExNext(a, fib), 0);
    show_fib(fib);
    DO(ExNext(a, fib), 0);
    DO(CreateDir("HTDEV:new"), 'l');
    DO(CreateDir("HTDEV:none"), 'l');
    DO(DeleteFile("HTDEV:old"), 0);
    DO(DeleteFile("HTDEV:none"), 0);
    DO(Rename("HTDEV:x", "HTDEV:y"), 0);
    DO(Rename("HTDEV:x", "HTVOL:y"), 0);
    DO(Rename("HTDEV:none", "HTDEV:y"), 0);
    DO(Rename("HTDEV:x", "SYS:y"), 0);
    DO(Rename("SYS:nothing-here", "HTDEV:y"), 0);
    DO(SetProtection("HTDEV:x", 5), 0);
    DO(SetProtection("HTDEV:none", 5), 0);
    DO(SetComment("HTDEV:x", "a note"), 0);
    DO(SetFileDate("HTDEV:x", &when), 0);
    DO(SetOwner("HTDEV:x", 0x10002), 0);

    /* Files. */
    f = DO(Open("HTDEV:f", MODE_OLDFILE), 'p');
    handle = (struct FileHandle *)BADDR(f);
    printf("  fh_Type is the port %s, fh_Port %ld, fh_Arg1 %ld\n",
           handle->fh_Type == port ? "yes" : "no", (LONG)handle->fh_Port, handle->fh_Arg1);
    DO(IsInteractive(f), 0);
    DO(Read(f, buf, 5), 0);
    DO(Read(f, buf, 80), 0);
    printf("  '%.5s'\n", buf);
    DO(Read(f, buf, 0), 0);
    DO(Read(f, buf, 99), 0);
    DO(Write(f, buf, 7), 0);
    DO(Write(f, buf, 99), 0);
    DO(Seek(f, 10, OFFSET_BEGINNING), 0);
    DO(Seek(f, 99, OFFSET_END), 0);
    DO(SetFileSize(f, 10, OFFSET_CURRENT), 0);
    DO(SetFileSize(f, 99, OFFSET_BEGINNING), 0);
    DO(ExamineFH(f, fib), 0);
    show_fib(fib);
    DO(DupLockFromFH(f), 'l');
    DO(ParentOfFH(f), 'l');
    DO(ChangeMode(CHANGE_FH, f, MODE_OLDFILE), 0);
    DO(Close(f), 0);
    f = DO(Open("HTDEV:f", MODE_NEWFILE), 'p');
    DO(Close(f), 0);
    f = DO(Open("HTVOL:f", MODE_READWRITE), 'p');
    DO(Close(f), 0);
    DO(Open("HTDEV:none", MODE_OLDFILE), 'p');
    f = DO(Open("HTDEV:f", MODE_OLDFILE), 'p');
    stuck = 1;
    DO(Close(f), 0);
    DO((UnLock(mode), 0), 0);
    stuck = 0;
    DO(IsFileSystem("HTDEV:"), 0);
    c = DO(Lock("HTDEV:g", SHARED_LOCK), 'l');
    f = DO(OpenFromLock(c), 'p');
    DO(Close(f), 0);

    /* Names without a device. */
    old = CurrentDir(a);
    printf("  pr_CurrentDir is the lock %s\n", me->pr_CurrentDir == a ? "yes" : "no");
    DO(Lock("rel", SHARED_LOCK), 'l');
    DO(Lock("", SHARED_LOCK), 'l');
    DO(Lock(":top", SHARED_LOCK), 'l');
    DO(Lock("/up", SHARED_LOCK), 'l');
    f = DO(Open("rel", MODE_OLDFILE), 'p');
    DO(Close(f), 0);
    DO(CreateDir("rel"), 'l');
    DO(DeleteFile("rel"), 0);
    DO(Rename("rel", "other"), 0);
    DO(Rename("rel", "HTDEV:other"), 0);
    DO(SetProtection("rel", 5), 0);
    dp = GetDeviceProc("rel", NULL);
    printf("GetDeviceProc: port ours %ld, lock is the current %s, flags %ld, node %s\n", (LONG)(dp->dvp_Port == port),
           dp->dvp_Lock == a ? "yes" : "no", dp->dvp_Flags, dp->dvp_DevNode ? "yes" : "no");
    FreeDeviceProc(dp);
    CreateNewProcTags(NP_Entry, (ULONG)child, NP_StackSize, 8000, TAG_DONE);
    while (!child_done)
        Delay(1);
    Delay(5);
    show("a process started here, its directory", child_done, 0, 0);
    DO(CurrentDir(old) == a, 0);
    DO((UnLock(a), 0), 0);

    /* Assigns. */
    a = Lock("HTDEV:one", SHARED_LOCK);
    b = Lock("HTDEV:two", SHARED_LOCK);
    count = 0;
    DO(AssignLock("HtAs", a), 0);
    DO(Lock("HTAS:x", SHARED_LOCK), 'l');
    DO(Lock("HTAS:", SHARED_LOCK), 'l');
    f = DO(Open("HTAS:x", MODE_OLDFILE), 'p');
    DO(Close(f), 0);
    DO(DeleteFile("HTAS:x"), 0);
    dp = GetDeviceProc("HTAS:x", NULL);
    printf("GetDeviceProc: port ours %ld, lock is the assign's %s, flags %ld, node %s\n", (LONG)(dp->dvp_Port == port),
           dp->dvp_Lock == a ? "yes" : "no", dp->dvp_Flags, dp->dvp_DevNode ? "yes" : "no");
    FreeDeviceProc(dp);
    DO(AssignLock("HtAs", 0), 0);

    /* What a process leaves when it ends. */
    f = Open("HTDEV:out", MODE_NEWFILE);
    child_done = 0;
    count = 0;
    CreateNewProcTags(NP_Entry, (ULONG)child, NP_StackSize, 8000, NP_CurrentDir, b, NP_Output, f, TAG_DONE);
    while (!child_done)
        Delay(1);
    Delay(5);
    show("a process with a directory and Output() of its own", child_done, 0, 0);

    /* One assign in place of another. */
    a = Lock("HTDEV:three", SHARED_LOCK);
    b = Lock("HTDEV:four", SHARED_LOCK);
    count = 0;
    DO(AssignLock("HtAs", a), 0);
    DO(AssignLock("HtAs", b), 0);
    DO(DeleteFile("HTAS:x"), 0);
    DO(AssignLock("HtAs", 0), 0);

    /* A handler that makes the handle one on NIL:. */
    f = DO(Open("HTDEV:nil", MODE_NEWFILE), 'p');
    DO(Write(f, buf, 7), 0);
    DO(Read(f, buf, 7), 0);
    /* Not closed: that crashes Kickstart 3.1 and 3.2. */

    /* A process there is no memory for. */
    a = Lock("HTDEV:five", SHARED_LOCK);
    old = CurrentDir(a);
    count = 0;
    DO(CreateNewProcTags(NP_Entry, (ULONG)child, NP_StackSize, 0x20000000, TAG_DONE), 0);
    Delay(5);
    show("later", 0, 0, 0);
    CurrentDir(old);
    UnLock(a);
    UnLock(host);

    RemDosEntry(dev);
    RemDosEntry(volume);
    DoPkt((struct MsgPort *)port, ACTION_QUIT, 0, 0, 0, 0, 0);
    return 0;
}

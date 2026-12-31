/* Runs programs from a volume of a handler process (issue #115). The program is
 * the handler too, a process of its own that serves HtDev: and HtVol:, with the
 * program's own file as `bin/prog` there, and `testlib_noauto`, beside it, as
 * `bin/noauto.library`, and `testdev` as `bin/test.device`. It is loaded and started from there in
 * every way there is; started with `child` it prints what it was given.
 *
 * Only LoadSeg()'s packets are printed, and of those not how the file is read:
 * the Shell has many of its own. What the handler has left at the end is. */
#include <stdlib.h>
#include "packetlog.h"

enum { ROOT, BIN, PROG, WORK, WORDS, EMPTY, BAD, LINK, LIB, LIB_LINK, ENDLESS, DEV, DEV_LINK, FIRST_NEW, NODES = 17 };
static struct Object {
    char name[16];
    LONG parent, dir; /* dir is a fib_DirEntryType */
    char *data;
    LONG size;
} nodes[NODES] = {
    {"HtVol", -1, 1},          {"bin", ROOT, 2},          {"prog", BIN, -3},
    {"work", ROOT, 2},         {"text", ROOT, -3, "some words\n", 11},
    {"empty", ROOT, -3},       {"bad", ROOT, -3},         {"link", ROOT, 3},
    {"noauto.library", BIN, -3},
    {"noauto.library", ROOT, 3}, {"endless", ROOT, -3},
    {"test.device", BIN, -3},
    {"test.device", ROOT, 3},
};

struct OpenFile {
    LONG node, at;
};
static struct OpenFile files[100];
static struct DosList *volume;
static char library_file[200]; /* where the link to a library leads */
static char device_file[200];  /* and to a device */
static volatile LONG locks, open_files, quiet, slow;

static LONG new_lock(LONG node, LONG access)
{
    struct FileLock *l = AllocMem(sizeof(*l), MEMF_PUBLIC | MEMF_CLEAR);
    l->fl_Key = node;
    l->fl_Access = access;
    l->fl_Task = port;
    l->fl_Volume = MKBADDR(volume);
    locks++;
    return MKBADDR(l);
}

static LONG node_of(LONG lock)
{
    return lock ? ((struct FileLock *)BADDR(lock))->fl_Key : ROOT;
}

/* The node of a path, or minus an error; `make` is whether to make a file. */
static LONG find(LONG lock, LONG bstr, LONG make)
{
    char path[256], *p = path, *colon;
    const UBYTE *b = (const UBYTE *)BADDR(bstr);
    LONG node = node_of(lock), i;
    memcpy(path, b + 1, b[0]);
    path[b[0]] = 0;
    if ((colon = strchr(path, ':')) != NULL)
        p = colon + 1;
    while (*p) {
        char *end = strchr(p, '/');
        LONG last = !end;
        if (nodes[node].dir == 3)
            return -ERROR_IS_SOFT_LINK;
        if (nodes[node].dir < 0)
            return -ERROR_OBJECT_WRONG_TYPE;
        if (end)
            *end = 0;
        if (!*p)
            node = nodes[node].parent;
        else {
            for (i = 0; i < NODES; i++)
                if (nodes[i].name[0] && nodes[i].parent == node && !stricmp(nodes[i].name, p))
                    break;
            if (i == NODES && last && make) {
                for (i = FIRST_NEW; i < NODES && nodes[i].name[0]; i++)
                    ;
                if (i == NODES)
                    return -ERROR_DISK_FULL;
                strncpy(nodes[i].name, p, 15);
                nodes[i].parent = node;
                nodes[i].dir = -3;
            }
            if (i == NODES)
                return -ERROR_OBJECT_NOT_FOUND;
            node = i;
        }
        if (node < 0)
            return -ERROR_OBJECT_NOT_FOUND;
        if (last)
            break;
        p = end + 1;
    }
    return nodes[node].dir == 3 ? -ERROR_IS_SOFT_LINK : node;
}

static void fill(LONG bptr, LONG node)
{
    struct FileInfoBlock *fib = (struct FileInfoBlock *)BADDR(bptr);
    memset(fib, 0, sizeof(*fib));
    fib->fib_DiskKey = node;
    fib->fib_DirEntryType = fib->fib_EntryType = nodes[node].dir;
    fib->fib_FileName[0] = strlen(nodes[node].name);
    strcpy((char *)fib->fib_FileName + 1, nodes[node].name);
    fib->fib_Size = nodes[node].size;
    fib->fib_NumBlocks = 1;
}

static void serve(void)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    port = &me->pr_MsgPort;
    for (;;) {
        struct Message *m;
        struct DosPacket *p;
        LONG res1 = DOSTRUE, res2 = 0, node = 0;
        WaitPort(port);
        m = GetMsg(port);
        p = (struct DosPacket *)m->mn_Node.ln_Name;
        if (!quiet && p->dp_Type != ACTION_READ && p->dp_Type != ACTION_SEEK &&
            p->dp_Type != ACTION_QUIT)
            log_packet(p);
        switch (p->dp_Type) {
        case ACTION_LOCATE_OBJECT:
            node = find(p->dp_Arg1, p->dp_Arg2, 0);
            if (node >= 0)
                res1 = new_lock(node, p->dp_Arg3);
            break;
        case ACTION_COPY_DIR:
            res1 = new_lock(node_of(p->dp_Arg1), SHARED_LOCK);
            break;
        case ACTION_PARENT:
            node = nodes[node_of(p->dp_Arg1)].parent;
            res1 = node < 0 ? 0 : new_lock(node, SHARED_LOCK);
            node = 0;
            break;
        case ACTION_FREE_LOCK:
            if (p->dp_Arg1) {
                FreeMem(BADDR(p->dp_Arg1), sizeof(struct FileLock));
                locks--;
            }
            break;
        case ACTION_SAME_LOCK:
            res1 = node_of(p->dp_Arg1) == node_of(p->dp_Arg2) ? DOSTRUE : DOSFALSE;
            break;
        case ACTION_EXAMINE_OBJECT:
            fill(p->dp_Arg2, node_of(p->dp_Arg1));
            break;
        case ACTION_EXAMINE_FH:
            fill(p->dp_Arg2, files[p->dp_Arg1].node);
            break;
        case ACTION_PARENT_FH:
            res1 = new_lock(nodes[files[p->dp_Arg1].node].parent, SHARED_LOCK);
            break;
        case ACTION_COPY_DIR_FH:
            res1 = new_lock(files[p->dp_Arg1].node, SHARED_LOCK);
            break;
        case ACTION_FINDINPUT:
        case ACTION_FINDOUTPUT:
        case ACTION_FINDUPDATE: {
            LONG i;
            node = find(p->dp_Arg2, p->dp_Arg3, p->dp_Type != ACTION_FINDINPUT);
            if (node >= 0 && nodes[node].dir > 0)
                node = -ERROR_OBJECT_WRONG_TYPE;
            if (node < 0)
                break;
            if (p->dp_Type == ACTION_FINDOUTPUT)
                nodes[node].size = 0;
            for (i = 1; files[i].node; i++)
                ;
            files[i].node = node;
            files[i].at = 0;
            ((struct FileHandle *)BADDR(p->dp_Arg1))->fh_Arg1 = i;
            open_files++;
            break;
        }
        case ACTION_READ: {
            struct OpenFile *f = &files[p->dp_Arg1];
            struct Object *n = &nodes[f->node];
            res1 = p->dp_Arg3;
            if (slow && res1 > 700)
                res1 = 700;
            if (res1 > n->size - f->at)
                res1 = n->size - f->at;
            if (f->node == ENDLESS) {
                res1 = p->dp_Arg3;
                memset((APTR)p->dp_Arg2, 'x', res1);
            } else if (f->node == BAD)
                res1 = -1, res2 = ERROR_SEEK_ERROR;
            else
                CopyMem(n->data + f->at, (APTR)p->dp_Arg2, res1);
            if (res1 > 0)
                f->at += res1;
            break;
        }
        case ACTION_WRITE: {
            struct OpenFile *f = &files[p->dp_Arg1];
            struct Object *n = &nodes[f->node];
            res1 = p->dp_Arg3;
            if (!n->data)
                n->data = AllocVec(2000, MEMF_PUBLIC);
            if (f->at + res1 > 2000) {
                res1 = -1;
                res2 = ERROR_DISK_FULL;
                break;
            }
            CopyMem((APTR)p->dp_Arg2, n->data + f->at, res1);
            f->at += res1;
            if (f->at > n->size)
                n->size = f->at;
            break;
        }
        case ACTION_SEEK: {
            struct OpenFile *f = &files[p->dp_Arg1];
            LONG to = p->dp_Arg2;
            res1 = f->at;
            if (p->dp_Arg3 == OFFSET_CURRENT)
                to += f->at;
            else if (p->dp_Arg3 == OFFSET_END)
                to += nodes[f->node].size;
            if (to < 0 || to > nodes[f->node].size)
                res1 = -1, res2 = ERROR_SEEK_ERROR;
            else
                f->at = to;
            break;
        }
        case ACTION_END:
            files[p->dp_Arg1].node = 0;
            open_files--;
            break;
        case ACTION_READ_LINK:
            strcpy((char *)p->dp_Arg3, strstr((char *)p->dp_Arg2, "library")  ? library_file
                   : strstr((char *)p->dp_Arg2, ".device") ? device_file
                                                                            : "HTDEV:bin/prog");
            res1 = strlen((char *)p->dp_Arg3);
            break;
        case ACTION_IS_FILESYSTEM:
            break;
        case ACTION_QUIT:
            Forbid();
            ReplyPkt(p, DOSTRUE, 0);
            return;
        default:
            node = -ERROR_ACTION_NOT_KNOWN;
        }
        if (node < 0) {
            res1 = p->dp_Type == ACTION_READ ? -1 : 0;
            res2 = -node;
        }
        ReplyPkt(p, res1, res2);
    }
}

/* The name of a lock if it is on the handler's volume. */
static void where(const char *what, BPTR lock)
{
    char name[100];
    if (!lock)
        strcpy(name, "none");
    else if (!NameFromLock(lock, name, 100))
        sprintf(name, "error %ld", IoErr());
    else if (strncmp(name, "HtVol:", 6))
        strcpy(name, "elsewhere");
    printf("  %s %s\n", what, name);
}

static volatile LONG worker_done;
static char worker_home[100];

/* A process of the child's: what it has for a home directory. */
static void worker(void)
{
    BPTR lock = GetProgramDir();
    if (!lock)
        strcpy(worker_home, "none");
    else if (!NameFromLock(lock, (STRPTR)worker_home, 100))
        strcpy(worker_home, "error");
    lock = Lock("PROGDIR:prog", SHARED_LOCK);
    strcat(worker_home, lock ? ", with prog" : ", without prog");
    UnLock(lock);
    Forbid();
    worker_done = 1;
}

/* The program as it is started from the volume. */
static int child(int argc, char **argv)
{
    char line[80];
    BPTR lock, old;
    LONG i;
    for (i = 2; i < argc; i++)
        printf("  argument '%s'\n", argv[i]);
    old = CurrentDir(0);
    CurrentDir(old);
    where("current directory", old);
    where("home directory", GetProgramDir());
    lock = Lock("PROGDIR:prog", SHARED_LOCK);
    where("PROGDIR:prog", lock);
    UnLock(lock);
    lock = Lock("", SHARED_LOCK);
    where("Lock(\"\")", lock);
    UnLock(lock);
    if (GetProgramName((STRPTR)line, 80))
        printf("  name '%s'\n", line);
    if (argc > 2 && !strcmp(argv[2], "read")) {
        while (FGets(Input(), (STRPTR)line, 80))
            printf("  read '%s'\n", line);
    }
    if (argc > 2 && !strcmp(argv[2], "items")) {
        while ((i = ReadItem((STRPTR)line, 80, NULL)) > 0)
            printf("  item %ld '%s'\n", i, line);
        printf("  item %ld\n", i);
    }
    if (argc > 2 && !strcmp(argv[2], "worker")) {
        CreateNewProcTags(NP_Entry, (ULONG)worker, NP_StackSize, 8000, TAG_DONE);
        while (!worker_done)
            Delay(1);
        Delay(5);
        printf("  the worker's home directory %s\n", worker_home);
    }
    fflush(stdout);
    return 5;
}

static void system_(const char *command, ULONG tag, ULONG value)
{
    LONG result, error;
    printf("System \"%s\"\n", command);
    fflush(stdout);
    SetIoErr(77);
    result = SystemTags((STRPTR)command, tag, value, TAG_DONE);
    error = IoErr();
    Flush(Output());
    if (result == -1 || result >= 10)
        printf("  -> %ld, IoErr %ld\n", result, error);
    else
        printf("  -> %ld\n", result);
    fflush(stdout);
}

static void content(LONG node)
{
    char *p = nodes[node].data, *end = p + nodes[node].size;
    printf("the file '%s' has:\n", nodes[node].name);
    while (p < end) {
        putchar('|');
        while (p < end && *p != '\n')
            putchar(*p++);
        putchar('\n');
        p++;
    }
    fflush(stdout);
}

static void loads(const char *name)
{
    LONG error;
    BPTR seg;
    printf("LoadSeg(\"%s\"): ", name);
    fflush(stdout);
    quiet = 0;
    SetIoErr(77);
    seg = LoadSeg((STRPTR)name);
    error = IoErr();
    quiet = 1;
    show(seg ? "loaded" : "failed", seg != 0, error, 0);
    if (seg)
        UnLoadSeg(seg);
}

static void opens(const char *name)
{
    struct Library *base = OpenLibrary((STRPTR)name, 0);
    printf("OpenLibrary(\"%s\"): %s\n", name, base ? "opened" : "failed");
    if (base) {
        struct Library *again = OpenLibrary((STRPTR)name, 0);
        printf("  '%s', the second time %s, open count %d\n", base->lib_Node.ln_Name,
               again == base ? "the same" : "another", base->lib_OpenCnt);
        CloseLibrary(again);
        CloseLibrary(base);
    }
    fflush(stdout);
}

/* OpenDevice() of a device that is not in memory, and goes from there again. */
static void devices(const char *name)
{
    struct MsgPort *reply = CreateMsgPort();
    struct IOStdReq *io = (struct IOStdReq *)CreateIORequest(reply, sizeof(*io));
    LONG error = OpenDevice((STRPTR)name, 0, (struct IORequest *)io, 0);
    printf("OpenDevice(\"%s\"): %ld, io_Error %d, device %s\n", name, error, io->io_Error,
           io->io_Device && (LONG)io->io_Device != -1 ? "set" : "none");
    if (!error) {
        struct Device *base = io->io_Device;
        struct IOStdReq again = *io;
        error = OpenDevice((STRPTR)name, 0, (struct IORequest *)&again, 0);
        printf("  '%s', the second time %s, open count %d\n", base->dd_Library.lib_Node.ln_Name,
               again.io_Device == base ? "the same" : "another", base->dd_Library.lib_OpenCnt);
        if (!error)
            CloseDevice((struct IORequest *)&again);
        /* testdev doesn't do this as it goes. */
        Forbid();
        Remove(&base->dd_Library.lib_Node);
        Permit();
        CloseDevice((struct IORequest *)io);
    }
    DeleteIORequest((struct IORequest *)io);
    DeleteMsgPort(reply);
    fflush(stdout);
}

static struct Device *volatile second;
static volatile LONG opened, may_close, closed;

/* A process that opens the device while the program does. */
static void second_opener(void)
{
    struct MsgPort *reply = CreateMsgPort();
    struct IOStdReq *io = (struct IOStdReq *)CreateIORequest(reply, sizeof(*io));
    LONG error = OpenDevice("HTDEV:bin/test.device", 0, (struct IORequest *)io, 0);
    second = error ? NULL : io->io_Device;
    opened = 1;
    while (!may_close)
        Delay(1);
    if (!error)
        CloseDevice((struct IORequest *)io);
    DeleteIORequest((struct IORequest *)io);
    DeleteMsgPort(reply);
    Forbid();
    closed = 1;
}

static void two_openers(void)
{
    struct MsgPort *reply = CreateMsgPort();
    struct IOStdReq *io = (struct IOStdReq *)CreateIORequest(reply, sizeof(*io));
    LONG error;
    CreateNewProcTags(NP_Entry, (ULONG)second_opener, NP_StackSize, 8000, NP_WindowPtr, -1,
                      TAG_DONE);
    error = OpenDevice("HTDEV:bin/test.device", 0, (struct IORequest *)io, 0);
    while (!opened)
        Delay(1);
    printf("two at once: %ld, %s, open count %d\n", error,
           second == io->io_Device ? "the same" : "another",
           error ? 0 : io->io_Device->dd_Library.lib_OpenCnt);
    if (!error) {
        Forbid();
        Remove(&io->io_Device->dd_Library.lib_Node);
        Permit();
        CloseDevice((struct IORequest *)io);
    }
    may_close = 1;
    while (!closed)
        Delay(1);
    DeleteIORequest((struct IORequest *)io);
    DeleteMsgPort(reply);
    fflush(stdout);
}

/* The file `name` beside the program, whose path is in `path`, as a node. */
static LONG take(char *path, const char *name, LONG node)
{
    BPTR file;
    *PathPart((STRPTR)path) = 0;
    AddPart((STRPTR)path, (STRPTR)name, 200);
    if (!(file = Open((STRPTR)path, MODE_OLDFILE)))
        return 0;
    Seek(file, 0, OFFSET_END);
    nodes[node].size = Seek(file, 0, OFFSET_BEGINNING);
    nodes[node].data = AllocVec(nodes[node].size, MEMF_PUBLIC);
    Read(file, nodes[node].data, nodes[node].size);
    Close(file);
    return 1;
}

int main(int argc, char **argv)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    struct DosList *dev;
    struct CommandLineInterface *cli = (struct CommandLineInterface *)BADDR(me->pr_CLI);
    static struct {
        BPTR next, lock;
    } dir __attribute__((aligned(4)));
    char name[200], line[260];
    BPTR file, old, bin, work, seg;
    LONG before;

    if (argc > 1 && !strcmp(argv[1], "child"))
        return child(argc, argv);

    me->pr_WindowPtr = (APTR)-1;
    NameFromLock(GetProgramDir(), (STRPTR)name, 200);
    AddPart((STRPTR)name, "testlib_noauto", 200);
    strcpy(library_file, name);
    strcpy(device_file, name);
    *PathPart((STRPTR)device_file) = 0;
    AddPart((STRPTR)device_file, "testdev", 200);
    if (!take(name, "testlib_noauto", LIB) || !take(name, "testdev", DEV) || !take(name, "runcalls", PROG))
        return 20;

    dev = MakeDosEntry("HtDev", DLT_DEVICE);
    volume = MakeDosEntry("HtVol", DLT_VOLUME);
    quiet = 1;
    CreateNewProcTags(NP_Entry, (ULONG)serve, NP_StackSize, 8000, NP_Priority, 5, NP_Name,
                      (ULONG)"runcalls handler", TAG_DONE);
    while (!port)
        Delay(1);
    dev->dol_Task = volume->dol_Task = (struct MsgPort *)port;
    AddDosEntry(dev);
    AddDosEntry(volume);

    bin = Lock("HTDEV:bin", SHARED_LOCK);
    work = Lock("HTDEV:work", SHARED_LOCK);
    before = locks;
    loads("HTDEV:bin/prog");
    loads("HTDEV:none");
    loads("HTDEV:bin");
    loads("HTDEV:text");
    loads("HTDEV:empty");
    loads("HTDEV:bad");
    loads("HTDEV:link");
    loads("HTDEV:endless");
    slow = 1;
    loads("HTVOL:bin/prog");
    slow = 0;
    old = CurrentDir(bin);
    loads("prog");
    seg = LoadSeg("prog");
    printf("RunCommand\n");
    fflush(stdout);
    printf("  -> %ld\n", RunCommand(seg, 8000, "child one\n", 10));
    UnLoadSeg(seg);

    system_("HTDEV:bin/prog child one \"two three\"", TAG_IGNORE, 0);
    system_("prog child", TAG_IGNORE, 0);
    CurrentDir(work);
    system_("/bin/prog child", TAG_IGNORE, 0);
    system_("prog child", TAG_IGNORE, 0);
    system_("HTDEV:link child", TAG_IGNORE, 0);
    system_("HTDEV:none child", TAG_IGNORE, 0);
    system_("HTDEV:text", TAG_IGNORE, 0);
    system_("HTDEV:bin", TAG_IGNORE, 0);
    system_("HTDEV:bin/prog child read <HTDEV:text", TAG_IGNORE, 0);
    system_("HTDEV:bin/prog child items \"a b\" <HTDEV:text", TAG_IGNORE, 0);
    system_("HTDEV:bin/prog child worker", TAG_IGNORE, 0);
    system_("HTDEV:bin/prog >out child", TAG_IGNORE, 0);
    content(FIRST_NEW);
    system_("HTDEV:bin/prog >>HTDEV:work/out child more", TAG_IGNORE, 0);
    content(FIRST_NEW);
    system_("HTDEV:bin/prog >HTDEV:none/out child", TAG_IGNORE, 0);
    file = Open("HTDEV:tagged", MODE_NEWFILE);
    system_("HTDEV:bin/prog child tagged", SYS_Output, file);
    Close(file);
    content(FIRST_NEW + 1);

    /* The program from where it really is, in a directory of the volume. */
    printf("System of a program elsewhere\n");
    fflush(stdout);
    sprintf(line, "\"%s\" child", name);
    printf("  -> %ld\n", SystemTags((STRPTR)line, TAG_DONE));
    sprintf(line, "\"%s\" >elsewhere child", name);
    printf("  -> %ld\n", SystemTags((STRPTR)line, TAG_DONE));
    content(FIRST_NEW + 2);

    /* On the command path. */
    if (cli) {
        dir.next = cli->cli_CommandDir;
        dir.lock = bin;
        cli->cli_CommandDir = MKBADDR(&dir);
        system_("prog child path", TAG_IGNORE, 0);
        cli->cli_CommandDir = dir.next;
    }

    printf("Execute\n");
    fflush(stdout);
    printf("  -> %ld\n", Execute("HTDEV:bin/prog child", 0, Output()));

    printf("asynchronous\n");
    fflush(stdout);
    printf("  -> %ld\n", SystemTags("HTDEV:bin/prog child later", SYS_Input, Open("NIL:", MODE_OLDFILE),
                                    SYS_Output, Open("HTDEV:later", MODE_NEWFILE), SYS_Asynch, TRUE,
                                    TAG_DONE));
    while (open_files)
        Delay(5);
    Delay(20);
    content(FIRST_NEW + 3);

    opens("HTDEV:bin/noauto.library");
    opens("HTDEV:noauto.library");
    opens("HTDEV:bin/none.library");
    opens("HTDEV:text");
    opens("noauto.library");
    CurrentDir(bin);
    opens("noauto.library");
    AssignLock("HTLIBS", Lock("HTDEV:bin", SHARED_LOCK));
    opens("HTLIBS:noauto.library");
    AssignLock("HTLIBS", 0);

    devices("HTDEV:bin/test.device");
    devices("HTDEV:test.device");
    devices("HTDEV:bin/none.device");
    devices("HTDEV:text");
    devices("HTDEV:bin/noauto.library");
    devices("test.device");
    CurrentDir(work);
    devices("test.device");
    devices("/bin/test.device");
    AssignLock("HTDEVS", Lock("HTDEV:bin", SHARED_LOCK));
    devices("HTDEVS:test.device");
    AssignLock("HTDEVS", 0);
    AssignAdd("DEVS", bin);
    devices("test.device");
    devices("none.device");
    RemAssignList("DEVS", bin);
    bin = Lock("HTDEV:bin", SHARED_LOCK);
    AssignAdd("DEVS", Lock("HTDEV:", SHARED_LOCK));
    devices("bin/test.device");
    file = Lock("HTDEV:", SHARED_LOCK);
    RemAssignList("DEVS", file);
    UnLock(file);
    Delay(20);

    two_openers();
    Delay(20);

    CurrentDir(old);
    printf("left: %ld locks, %ld files\n", locks - before, open_files);
    UnLock(bin);
    UnLock(work);
    RemDosEntry(dev);
    RemDosEntry(volume);
    DoPkt((struct MsgPort *)port, ACTION_QUIT, 0, 0, 0, 0, 0);
    printf("done\n");
    return 0;
}

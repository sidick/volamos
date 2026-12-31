/* notifies: which changes StartNotify() tells of, and how (issue #523). It
 * makes the directory "notifies" in the directory that is its argument, works in
 * it, and deletes it. */
#include <stdio.h>
#include <string.h>
#include <dos/dosextens.h>
#include <dos/dostags.h>
#include <dos/notify.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <proto/icon.h>

#define WATCHED 9
static const char *const names[WATCHED] = {
    "",     "file", "none",   "sub", "sub/deep", "/",
    /* A hard and a soft link to "file", and it in another case. */
    "hard", "soft", "FILE",
};
static const char *const labels[WATCHED] = {
    "dir", "file", "none", "sub", "sub/deep", "parent", "hard", "soft", "FILE",
};
static struct NotifyRequest requests[WATCHED];
static struct MsgPort *port;

static void start(struct NotifyRequest *request, const char *name, ULONG flags)
{
    memset(request, 0, sizeof(*request));
    request->nr_Name = (STRPTR)name;
    request->nr_Flags = flags;
    request->nr_stuff.nr_Msg.nr_Port = port;
}

/* The messages since the last time, by request. */
static void told(const char *what)
{
    struct NotifyMessage *m;
    int count[WATCHED], i;
    memset(count, 0, sizeof(count));
    Delay(5);
    while ((m = (struct NotifyMessage *)GetMsg(port))) {
        count[m->nm_NReq - requests]++;
        ReplyMsg(&m->nm_ExecMessage);
    }
    printf("%s:", what);
    for (i = 0; i < WATCHED; i++)
        if (count[i] == 1)
            printf(" %s", labels[i]);
        else if (count[i])
            printf(" %s*%d", labels[i], count[i]);
    printf("\n");
}

static BPTR file;
#define DO(call) (SetIoErr(0), (call) ? (void)0 : (void)printf("%s: IoErr %ld\n", #call, IoErr()), told(#call))

static void changes(void)
{
    static struct DateStamp date = {1000, 1, 1};
    BPTR lock;
    int i;
    for (i = 0; i < WATCHED; i++) {
        LONG ok;
        start(&requests[i], names[i], NRF_SEND_MESSAGE);
        SetIoErr(77);
        ok = StartNotify(&requests[i]);
        printf("StartNotify %s: %ld %ld\n", labels[i], ok, IoErr());
    }
    told("started");
    DO(file = Open("file", MODE_OLDFILE));
    DO(Read(file, &i, 1) == 1);
    DO(Close(file));
    DO(file = Open("file", MODE_OLDFILE));
    DO(Write(file, "x", 1) == 1);
    DO(Write(file, "y", 1) == 1);
    DO(Close(file));
    DO(file = Open("file", MODE_READWRITE));
    DO(Close(file));
    DO(file = Open("file", MODE_READWRITE));
    DO(SetFileSize(file, 1, OFFSET_BEGINNING) == 1);
    DO(Close(file));
    DO(file = Open("file", MODE_NEWFILE));
    DO(Close(file));
    DO(file = Open("hard", MODE_OLDFILE));
    DO(Write(file, "x", 1) == 1);
    DO(Close(file));
    DO(SetProtection("file", 0));
    DO(SetProtection("hard", 0));
    DO(file = Open("none", MODE_NEWFILE));
    DO(Write(file, "x", 1) == 1);
    DO(Close(file));
    DO(SetProtection("none", FIBF_DELETE));
    DO(SetProtection("none", 0));
    DO(SetComment("none", "text"));
    DO(SetFileDate("none", &date));
    DO(SetOwner("none", 0));
    DO(DeleteFile("none"));
    DO(!DeleteFile("none"));
    DO(file = Open("none", MODE_READWRITE));
    DO(Close(file));
    DO(Rename("none", "other"));
    DO(Rename("other", "none"));
    DO(Rename("none", "sub/none"));
    DO(Rename("sub/none", "none"));
    DO(DeleteFile("none"));
    DO(lock = CreateDir("none"));
    DO((UnLock(lock), 1));
    DO(file = Open("none/in", MODE_NEWFILE));
    DO(Close(file));
    DO(DeleteFile("none/in"));
    DO(DeleteFile("none"));
    DO(lock = Lock("file", SHARED_LOCK));
    DO(MakeLink("none", lock, LINK_HARD));
    DO((UnLock(lock), 1));
    DO(DeleteFile("none"));
    DO(MakeLink("none", (LONG)"file", LINK_SOFT));
    DO(DeleteFile("none"));
    DO(file = Open("sub/deep", MODE_OLDFILE));
    DO(Write(file, "x", 1) == 1);
    DO(Close(file));
    DO(SetProtection("sub", 0));
    DO(SetComment("sub", "text"));
    DO(SetFileDate("sub", &date));
    DO(Rename("sub", "moved"));
    DO(file = Open("moved/deep", MODE_OLDFILE));
    DO(Write(file, "x", 1) == 1);
    DO(Close(file));
    DO(Rename("moved", "sub"));
    DO(Rename("file", "none"));
    DO(file = Open("none", MODE_OLDFILE));
    DO(Write(file, "x", 1) == 1);
    DO(Close(file));
    DO(Rename("none", "file"));
    DO(DeleteFile("file"));
    DO(file = Open("file", MODE_NEWFILE));
    DO(Close(file));
    DO(DeleteFile("sub/deep"));
    DO(file = Open("sub/deep", MODE_NEWFILE));
    DO(Close(file));
    for (i = 0; i < WATCHED; i++)
        EndNotify(&requests[i]);
    file = Open("file", MODE_NEWFILE);
    Close(file);
    told("ended");
}

static void write_file(void)
{
    BPTR f = Open("file", MODE_NEWFILE);
    Close(f);
    Delay(5);
}

static int waiting(void)
{
    struct Node *n;
    int count = 0;
    for (n = port->mp_MsgList.lh_Head; n->ln_Succ; n = n->ln_Succ)
        count++;
    return count;
}

/* The FFS leaves messages at the port after EndNotify(). */
static void empty(void)
{
    struct Message *m;
    while ((m = GetMsg(port)))
        ReplyMsg(m);
    Delay(5);
}

static void details(void)
{
    struct NotifyRequest *r = &requests[0];
    struct NotifyMessage *m;
    static const char *const bad[] = {"nodir/file", "NOSUCH:file", "NIL:", "CON:", "soft",
                                      "softdir/deep", "file/x", "nodir/", "file/"};
    LONG ok, bit;
    int i;

    start(r, "file", NRF_SEND_MESSAGE | NRF_NOTIFY_INITIAL);
    StartNotify(r);
    Delay(5);
    m = (struct NotifyMessage *)GetMsg(port);
    printf("initial: %s\n", m ? "yes" : "no");
    if (m) {
        printf("type %d, length %d, class %lx, code %x, request %d, reply port %d\n",
               m->nm_ExecMessage.mn_Node.ln_Type, m->nm_ExecMessage.mn_Length, (long)m->nm_Class,
               m->nm_Code, m->nm_NReq == r, m->nm_ExecMessage.mn_ReplyPort == r->nr_Handler);
        printf("not replied: count %ld, flags %lx\n", r->nr_MsgCount, r->nr_Flags);
        write_file();
        write_file();
        printf("two more: %d waiting, count %ld\n", waiting(), r->nr_MsgCount);
        ReplyMsg(&m->nm_ExecMessage);
        Delay(5);
    }
    EndNotify(r);
    printf("ended: %d waiting, flags %lx\n", waiting(), r->nr_Flags);

    empty();

    start(r, "file", NRF_SEND_MESSAGE | NRF_WAIT_REPLY);
    StartNotify(r);
    write_file();
    printf("wait reply: %d waiting, count %ld, flags %lx\n", waiting(), r->nr_MsgCount,
           r->nr_Flags);
    write_file();
    write_file();
    printf("two more: %d waiting, count %ld, flags %lx\n", waiting(), r->nr_MsgCount,
           r->nr_Flags);
    if ((m = (struct NotifyMessage *)GetMsg(port))) {
        ReplyMsg(&m->nm_ExecMessage);
        Delay(5);
        printf("replied: %d waiting, count %ld, flags %lx\n", waiting(), r->nr_MsgCount,
               r->nr_Flags);
    }
    if ((m = (struct NotifyMessage *)GetMsg(port))) {
        ReplyMsg(&m->nm_ExecMessage);
        Delay(5);
        printf("replied: %d waiting, count %ld, flags %lx\n", waiting(), r->nr_MsgCount,
               r->nr_Flags);
    }
    write_file();
    printf("another: %d waiting\n", waiting());
    EndNotify(r);
    printf("ended: %d waiting\n", waiting());
    empty();

    bit = AllocSignal(-1);
    start(r, "file", NRF_SEND_SIGNAL);
    r->nr_stuff.nr_Signal.nr_Task = FindTask(0);
    r->nr_stuff.nr_Signal.nr_SignalNum = bit;
    StartNotify(r);
    printf("signal: %d", !!(SetSignal(0, 1L << bit) & 1L << bit));
    write_file();
    printf(" %d", !!(SetSignal(0, 1L << bit) & 1L << bit));
    printf(" %d, count %ld\n", !!(SetSignal(0, 1L << bit) & 1L << bit), r->nr_MsgCount);
    EndNotify(r);
    start(r, "file", NRF_SEND_SIGNAL | NRF_NOTIFY_INITIAL);
    r->nr_stuff.nr_Signal.nr_Task = FindTask(0);
    r->nr_stuff.nr_Signal.nr_SignalNum = bit;
    StartNotify(r);
    Delay(5);
    printf("initial signal: %d\n", !!(SetSignal(0, 1L << bit) & 1L << bit));
    EndNotify(r);
    FreeSignal(bit);

    for (i = 0; i < sizeof(bad) / sizeof(*bad); i++) {
        start(r, bad[i], NRF_SEND_MESSAGE);
        SetIoErr(77);
        ok = StartNotify(r);
        printf("StartNotify '%s': %ld %ld", bad[i], ok, ok ? 0 : IoErr());
        printf(", full name %s, handler %s\n",
               !r->nr_FullName                       ? "0"
               : r->nr_FullName == r->nr_Name        ? "the name"
                                                     : (char *)r->nr_FullName,
               r->nr_Handler ? "set" : "0");
        if (ok)
            EndNotify(r);
    }
    start(r, "file", NRF_SEND_MESSAGE);
    ok = StartNotify(r);
    printf("full name of 'file': %s\n", strchr((char *)r->nr_FullName, ':') + 1);
    EndNotify(r);
    printf("after EndNotify: full name %s, handler %s\n", r->nr_FullName ? "set" : "0",
           r->nr_Handler ? "set" : "0");
    /* No way to be told. */
    start(r, "file", 0);
    ok = StartNotify(r);
    printf("no flags: %ld\n", ok);
    if (ok)
        EndNotify(r);

    /* Changes that other processes make. */
    start(r, "file", NRF_SEND_MESSAGE);
    StartNotify(r);
    SystemTags("Echo >file text", TAG_DONE);
    Delay(5);
    printf("by a command: %d\n", waiting());
    EndNotify(r);
}

static void make(const char *name);

/* A process that makes a change after a while. */
static void child(void)
{
    Delay(10);
    make("file");
}

/* main() sleeps until then. */
static void asleep(void)
{
    struct NotifyRequest *r = &requests[0];
    struct NotifyMessage *m;
    empty();
    start(r, "file", NRF_SEND_MESSAGE);
    StartNotify(r);
    CreateNewProcTags(NP_Entry, (ULONG)child, TAG_DONE);
    WaitPort(port);
    m = (struct NotifyMessage *)GetMsg(port);
    printf("woken by a process: %s\n", m->nm_NReq == r ? "yes" : "no");
    ReplyMsg(&m->nm_ExecMessage);
    Delay(5);
    EndNotify(r);
}

/* Changes through soft links, one to a file and one to a directory. */
static void through_links(void)
{
    int i;
    empty();
    for (i = 0; i < WATCHED; i++) {
        start(&requests[i], names[i], NRF_SEND_MESSAGE);
        StartNotify(&requests[i]);
    }
    DO(file = Open("soft", MODE_OLDFILE));
    DO(Write(file, "x", 1) == 1);
    DO(Close(file));
    DO(SetProtection("soft", 0));
    DO(file = Open("softdir/deep", MODE_OLDFILE));
    DO(Write(file, "x", 1) == 1);
    DO(Close(file));
    DO(SetProtection("softdir/deep", 0));
    DO(file = Open("softdir/new", MODE_NEWFILE));
    DO(Close(file));
    DO(DeleteFile("softdir/new"));
    DO(Rename("soft", "none"));
    DO(Rename("none", "soft"));
    for (i = 0; i < WATCHED; i++)
        EndNotify(&requests[i]);
}

static void idle(void)
{
    Delay(10);
}

/* EndNotify() while a change waits for a reply, and a file that is closed as its
 * process ends. */
static void ends(void)
{
    struct NotifyRequest *r = &requests[0];
    struct NotifyMessage *m;
    BPTR out;
    empty();
    start(r, "file", NRF_SEND_MESSAGE | NRF_WAIT_REPLY);
    StartNotify(r);
    write_file();
    write_file();
    if ((m = (struct NotifyMessage *)GetMsg(port))) {
        EndNotify(r);
        ReplyMsg(&m->nm_ExecMessage);
        Delay(5);
        printf("replied after the end: %d waiting\n", waiting());
    }
    empty();
    out = Open("file", MODE_NEWFILE);
    Write(out, "x", 1);
    start(r, "file", NRF_SEND_MESSAGE);
    StartNotify(r);
    CreateNewProcTags(NP_Entry, (ULONG)idle, NP_Output, out, NP_CloseOutput, TRUE, TAG_DONE);
    WaitPort(port);
    printf("woken as a process ends: yes\n");
    empty();
    EndNotify(r);
}

static void make(const char *name)
{
    BPTR f = Open((STRPTR)name, MODE_NEWFILE);
    Write(f, "text", 4);
    Close(f);
}

static volatile int interrupts;
static void interrupt(void)
{
    interrupts++;
}

/* With a second argument: what isn't in the comparison with a real filesystem. */
static void more(void)
{
    static struct Interrupt soft;
    struct NotifyRequest *r = &requests[0];
    int seen;
    empty();
    start(r, "file", NRF_SEND_MESSAGE | NRF_WAIT_REPLY);
    StartNotify(r);
    write_file();
    write_file();
    printf("due: %d waiting, flags %lx\n", waiting(), r->nr_Flags);
    EndNotify(r);
    Delay(5);
    printf("ended: %d waiting\n", waiting());
    empty();

    soft.is_Code = (void (*)())interrupt;
    port->mp_Flags = PA_SOFTINT;
    port->mp_SigTask = &soft;
    start(r, "file", NRF_SEND_MESSAGE);
    StartNotify(r);
    make("file");
    seen = interrupts;
    port->mp_Flags = PA_SIGNAL;
    port->mp_SigTask = FindTask(0);
    printf("interrupts by the end of Close: %d\n", seen);
    EndNotify(r);
    empty();

    /* A file that is opened by packet, and its handle freed without a close. */
    {
        static ULONG name[] = {0x0466696C, 0x65000000}; /* "file" as a BSTR */
        struct FileHandle *fh = AllocDosObject(DOS_FILEHANDLE, NULL);
        BPTR dir = Lock("", SHARED_LOCK);
        struct MsgPort *handler = ((struct FileLock *)BADDR(dir))->fl_Task;
        start(r, "file", NRF_SEND_MESSAGE);
        StartNotify(r);
        printf("opened: %ld", DoPkt3(handler, ACTION_FINDOUTPUT, MKBADDR(fh), dir, MKBADDR(name)));
        printf(", %d waiting\n", waiting());
        FreeDosObject(DOS_FILEHANDLE, fh);
        printf("freed: %d waiting\n", waiting());
        EndNotify(r);
        UnLock(dir);
    }
    empty();

    /* A default icon, whose directory is made with it. */
    {
        struct DiskObject *icon = GetDefDiskObject(WBTOOL);
        start(r, "ENV:", NRF_SEND_MESSAGE);
        StartNotify(r);
        printf("icon: %d", PutDefDiskObject(icon) != 0);
        printf(", %d waiting\n", waiting());
        EndNotify(r);
        FreeDiskObject(icon);
    }
}

int main(int argc, char **argv)
{
    BPTR top = Lock((STRPTR)argv[1], SHARED_LOCK), dir, old, lock;
    struct Process *me = (struct Process *)FindTask(0);
    APTR window = me->pr_WindowPtr;
    me->pr_WindowPtr = (APTR)-1;
    port = CreateMsgPort();
    old = CurrentDir(top);
    UnLock(CreateDir("notifies"));
    dir = Lock("notifies", SHARED_LOCK);
    CurrentDir(dir);
    UnLock(CreateDir("sub"));
    make("file");
    make("sub/deep");
    lock = Lock("file", SHARED_LOCK);
    MakeLink("hard", lock, LINK_HARD);
    UnLock(lock);
    MakeLink("soft", (LONG)"file", LINK_SOFT);
    if (argc > 2)
        more();
    else
        changes();
    MakeLink("softdir", (LONG)"sub", LINK_SOFT);
    if (argc <= 2) {
        details();
        asleep();
        through_links();
        ends();
    }
    DeleteFile("softdir");
    DeleteFile("soft");
    DeleteFile("hard");
    DeleteFile("file");
    DeleteFile("sub/deep");
    DeleteFile("sub");
    CurrentDir(top);
    UnLock(dir);
    DeleteFile("notifies");
    UnLock(CurrentDir(old));
    DeleteMsgPort(port);
    me->pr_WindowPtr = window;
    return 0;
}

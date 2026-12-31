/*
 * What dos.library calls do to an object that something else holds, and to one
 * that is protected; and results of a few calls that are easy to get wrong.
 *
 *   doscalls DF0:
 *
 * Each line has a call, its result (yes or no for a pointer) and IoErr(), which
 * is 77 before every call. Everything happens in a new directory "doscalls" on
 * the volume, which is removed again.
 */
#include <exec/types.h>
#include <exec/memory.h>
#include <dos/dos.h>
#include <dos/dosextens.h>
#include <dos/record.h>
#include <dos/stdio.h>
#include <dos/dosasl.h>
#include <dos/dostags.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <string.h>

static LONG result, error;
static UBYTE text[256];

#define NUMBER(call) (SetIoErr(77), result = (LONG)(call), error = IoErr(), \
    printf("  %s: %ld, IoErr %ld\n", #call, result, error), result)
#define POINTER(call) (SetIoErr(77), result = (LONG)(call), error = IoErr(), \
    printf("  %s: %s, IoErr %ld\n", #call, result ? "yes" : "no", error), result)

static void make(const char *name, const char *content)
{
    BPTR file;

    SetProtection(name, 0);
    file = Open(name, MODE_NEWFILE);
    if (!file) {
        printf("can't make %s: %ld\n", name, IoErr());
        return;
    }
    Write(file, content, strlen(content));
    Close(file);
}

/* What is tried on "file" while something holds it. */
static void try_file(void)
{
    static struct DateStamp date = {5000, 0, 0};
    BPTR got;

    if ((got = POINTER(Lock("file", SHARED_LOCK))))
        UnLock(got);
    if ((got = POINTER(Lock("file", EXCLUSIVE_LOCK))))
        UnLock(got);
    if ((got = POINTER(Open("file", MODE_OLDFILE))))
        Close(got);
    if ((got = POINTER(Open("file", MODE_READWRITE))))
        Close(got);
    if ((got = POINTER(Open("file", MODE_NEWFILE))))
        Close(got);
    NUMBER(SetProtection("file", 0));
    NUMBER(SetComment("file", "note"));
    NUMBER(SetFileDate("file", &date));
    if (NUMBER(Rename("file", "file2")))
        Rename("file2", "file");
    if (NUMBER(DeleteFile("file")))
        make("file", "content");
}

static void held_files(void)
{
    BPTR held, other;

    printf("nothing\n");
    try_file();
    printf("a shared lock\n");
    held = Lock("file", SHARED_LOCK);
    try_file();
    if ((other = POINTER(DupLock(held))))
        UnLock(other);
    NUMBER(ChangeMode(CHANGE_LOCK, held, EXCLUSIVE_LOCK));
    NUMBER(ChangeMode(CHANGE_LOCK, held, SHARED_LOCK));
    other = Lock("file", SHARED_LOCK);
    NUMBER(ChangeMode(CHANGE_LOCK, held, EXCLUSIVE_LOCK));
    UnLock(other);
    UnLock(held);
    printf("an exclusive lock\n");
    held = Lock("file", EXCLUSIVE_LOCK);
    try_file();
    if ((other = POINTER(DupLock(held))))
        UnLock(other);
    if ((other = POINTER(ParentDir(held))))
        UnLock(other);
    NUMBER(SameLock(held, held));
    NUMBER(NameFromLock(held, text, 200) != 0);
    UnLock(held);
    printf("a MODE_OLDFILE handle\n");
    held = Open("file", MODE_OLDFILE);
    try_file();
    if ((other = POINTER(DupLockFromFH(held))))
        UnLock(other);
    NUMBER(ChangeMode(CHANGE_FH, held, EXCLUSIVE_LOCK));
    try_file();
    Close(held);
    printf("a MODE_READWRITE handle\n");
    held = Open("file", MODE_READWRITE);
    try_file();
    if ((other = POINTER(DupLockFromFH(held))))
        UnLock(other);
    Close(held);
    printf("a MODE_NEWFILE handle\n");
    held = Open("file", MODE_NEWFILE);
    try_file();
    if ((other = POINTER(DupLockFromFH(held))))
        UnLock(other);
    if ((other = POINTER(ParentOfFH(held))))
        UnLock(other);
    Close(held);
    printf("OpenFromLock\n");
    held = Lock("file", SHARED_LOCK);
    if ((other = POINTER(OpenFromLock(held)))) {
        NUMBER(Read(other, text, 1) >= 0);
        if ((held = POINTER(Lock("file", SHARED_LOCK))))
            UnLock(held);
        Close(other);
    } else
        UnLock(held);
    held = Lock("file", EXCLUSIVE_LOCK);
    if ((other = POINTER(OpenFromLock(held)))) {
        if ((held = POINTER(Lock("file", SHARED_LOCK))))
            UnLock(held);
        Close(other);
    } else
        UnLock(held);
    held = Lock("dir", SHARED_LOCK);
    if ((other = POINTER(OpenFromLock(held))))
        Close(other);
    else
        UnLock(held);
}

/* The same for a directory. */
static void try_dir(void)
{
    BPTR got;

    if ((got = POINTER(Lock("dir", SHARED_LOCK))))
        UnLock(got);
    if ((got = POINTER(Lock("dir", EXCLUSIVE_LOCK))))
        UnLock(got);
    if ((got = POINTER(Lock("dir/inside", SHARED_LOCK))))
        UnLock(got);
    if ((got = POINTER(Open("dir/new", MODE_NEWFILE)))) {
        Close(got);
        DeleteFile("dir/new");
    }
    NUMBER(SetProtection("dir", 0));
    NUMBER(SetComment("dir", "note"));
    if (NUMBER(Rename("dir", "dir2")))
        Rename("dir2", "dir");
    NUMBER(DeleteFile("dir"));
    if (NUMBER(DeleteFile("empty")))
        UnLock(CreateDir("empty"));
}

static void held_dirs(void)
{
    BPTR held, other, old;
    static struct FileInfoBlock *fib;

    fib = AllocDosObject(DOS_FIB, NULL);
    printf("a shared lock on the directories\n");
    held = Lock("dir", SHARED_LOCK);
    other = Lock("empty", SHARED_LOCK);
    try_dir();
    UnLock(other);
    UnLock(held);
    printf("an exclusive lock on the directories\n");
    held = Lock("dir", EXCLUSIVE_LOCK);
    other = Lock("empty", EXCLUSIVE_LOCK);
    try_dir();
    UnLock(other);
    NUMBER(Examine(held, fib));
    NUMBER(ExNext(held, fib));
    if ((other = POINTER(DupLock(held))))
        UnLock(other);
    NUMBER(NameFromLock(held, text, 200) != 0);
    old = CurrentDir(held);
    if ((other = POINTER(Lock("inside", SHARED_LOCK)))) {
        BPTR parent;

        NUMBER(NameFromLock(other, text, 200) != 0);
        parent = POINTER(ParentDir(other));
        if (parent)
            UnLock(parent);
        UnLock(other);
    }
    if ((other = POINTER(Lock("", SHARED_LOCK))))
        UnLock(other);
    CurrentDir(old);
    UnLock(held);
    printf("CreateDir's lock\n");
    held = POINTER(CreateDir("made"));
    if ((other = POINTER(Lock("made", SHARED_LOCK))))
        UnLock(other);
    NUMBER(DeleteFile("made"));
    UnLock(held);
    NUMBER(DeleteFile("made"));
    printf("the volume\n");
    held = POINTER(Lock(":", EXCLUSIVE_LOCK));
    if ((other = POINTER(Lock(":", SHARED_LOCK))))
        UnLock(other);
    if (held)
        UnLock(held);
    FreeDosObject(DOS_FIB, fib);
}

static void protection(void)
{
    static const struct {
        const char *name;
        LONG bits;
    } sets[] = {
        {"read", FIBF_READ}, {"write", FIBF_WRITE},
        {"execute", FIBF_EXECUTE}, {"delete", FIBF_DELETE},
    };
    BPTR got;
    int i;

    for (i = 0; i < 4; i++) {
        printf("protected from %s\n", sets[i].name);
        make("file", "content");
        SetProtection("file", sets[i].bits);
        if ((got = POINTER(Open("file", MODE_OLDFILE)))) {
            NUMBER(Read(got, text, 3) == 3);
            NUMBER(Write(got, "x", 1));
            NUMBER(SetFileSize(got, 2, OFFSET_BEGINNING));
            Close(got);
        }
        SetProtection("file", sets[i].bits);
        if ((got = POINTER(Open("file", MODE_READWRITE))))
            Close(got);
        SetProtection("file", sets[i].bits);
        if ((got = POINTER(Open("file", MODE_NEWFILE))))
            Close(got);
        make("file", "content");
        SetProtection("file", sets[i].bits);
        if (NUMBER(Rename("file", "file2")))
            Rename("file2", "file");
        NUMBER(SetComment("file", "other"));
        if (NUMBER(DeleteFile("file")))
            make("file", "content");
        SetProtection("empty", sets[i].bits);
        if (NUMBER(DeleteFile("empty")))
            UnLock(CreateDir("empty"));
        SetProtection("empty", 0);
    }
    printf("protected from write and delete\n");
    make("file", "content");
    SetProtection("file", FIBF_WRITE | FIBF_DELETE);
    if ((got = POINTER(Open("file", MODE_NEWFILE))))
        Close(got);
    make("file", "content");
}

static void records(void)
{
    BPTR one = Open("file", MODE_OLDFILE), two = Open("file", MODE_OLDFILE);
    struct RecordLock list[3];

    printf("records\n");
    NUMBER(LockRecord(one, 0, 4, REC_EXCLUSIVE, 0));
    NUMBER(LockRecord(one, 0, 4, REC_EXCLUSIVE, 0));
    NUMBER(LockRecord(two, 0, 4, REC_EXCLUSIVE, 0));
    NUMBER(LockRecord(two, 0, 4, REC_EXCLUSIVE, 10));
    NUMBER(LockRecord(two, 0, 4, REC_EXCLUSIVE_IMMED, 0));
    NUMBER(LockRecord(two, 0, 4, REC_SHARED_IMMED, 0));
    NUMBER(LockRecord(two, 3, 4, REC_SHARED_IMMED, 0));
    NUMBER(LockRecord(two, 4, 4, REC_SHARED_IMMED, 0));
    NUMBER(LockRecord(one, 4, 4, REC_SHARED_IMMED, 0));
    NUMBER(LockRecord(one, 4, 4, REC_EXCLUSIVE_IMMED, 0));
    NUMBER(LockRecord(one, 100, 0, REC_EXCLUSIVE_IMMED, 0));
    NUMBER(LockRecord(one, 200, 4, 9, 0));
    NUMBER(UnLockRecord(two, 0, 4));
    NUMBER(UnLockRecord(one, 0, 3));
    NUMBER(UnLockRecord(one, 0, 4));
    NUMBER(UnLockRecord(one, 0, 4));
    NUMBER(UnLockRecord(two, 4, 4));
    NUMBER(UnLockRecord(one, 4, 4));
    NUMBER(UnLockRecord(one, 100, 0));
    NUMBER(LockRecord(one, 0, 4, REC_EXCLUSIVE_IMMED, 0));
    NUMBER(Close(one) != 0);
    NUMBER(LockRecord(two, 0, 4, REC_EXCLUSIVE_IMMED, 0));
    NUMBER(UnLockRecord(two, 0, 4));
    /* A record stays locked after Close(), until the file is made anew. */
    Close(two);
    DeleteFile("file");
    make("other", "content");
    one = Open("other", MODE_OLDFILE);
    two = Open("other", MODE_OLDFILE);
    memset(list, 0, sizeof(list));
    list[0].rec_FH = one;
    list[0].rec_Length = 2;
    list[0].rec_Mode = REC_EXCLUSIVE_IMMED;
    list[1] = list[0];
    list[1].rec_Offset = 2;
    NUMBER(LockRecords(list, 0));
    NUMBER(LockRecord(two, 2, 1, REC_SHARED_IMMED, 0));
    NUMBER(UnLockRecords(list));
    NUMBER(LockRecord(two, 2, 1, REC_SHARED_IMMED, 0));
    NUMBER(LockRecords(list, 0));
    NUMBER(LockRecord(two, 0, 1, REC_SHARED_IMMED, 0));
    NUMBER(UnLockRecords(list));
    NUMBER(LockRecord(two, 0, 4, REC_EXCLUSIVE_IMMED, 0));
    NUMBER(LockRecords(list, 0));
    NUMBER(UnLockRecord(two, 0, 4));
    Close(one);
    Close(two);
    DeleteFile("other");
}

static void positions(void)
{
    BPTR file;

    make("file", "content");
    file = Open("file", MODE_OLDFILE);
    printf("positions\n");
    NUMBER(Seek(file, 2, OFFSET_BEGINNING));
    NUMBER(Seek(file, 1, 5));
    NUMBER(Seek(file, 1, -2));
    NUMBER(Seek(file, 0, OFFSET_CURRENT));
    NUMBER(Seek(file, -5, OFFSET_CURRENT));
    NUMBER(Seek(file, 100, OFFSET_BEGINNING));
    NUMBER(Seek(file, 0, OFFSET_CURRENT));
    NUMBER(SetFileSize(file, -1, OFFSET_BEGINNING));
    NUMBER(SetFileSize(file, -1, OFFSET_CURRENT));
    NUMBER(Seek(file, 0, OFFSET_END));
    NUMBER(SetFileSize(file, 3, 5));
    NUMBER(Seek(file, 0, OFFSET_END));
    NUMBER(SetFileSize(file, -100, OFFSET_END));
    NUMBER(Seek(file, 0, OFFSET_END));
    NUMBER(SetMode(file, 0));
    NUMBER(SetMode(file, 1));
    Close(file);
    make("file", "content");
    file = Open("file", MODE_OLDFILE);
    printf("UnGetC\n");
    NUMBER(UnGetC(file, -1));
    NUMBER(FGetC(file));
    NUMBER(UnGetC(file, -1));
    NUMBER(FGetC(file));
    NUMBER(UnGetC(file, 'x'));
    NUMBER(UnGetC(file, 'y'));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(UnGetC(file, 0));
    NUMBER(FGetC(file));
    while (FGetC(file) >= 0)
        ;
    NUMBER(FGetC(file));
    NUMBER(UnGetC(file, -1));
    NUMBER(FGetC(file));
    Close(file);
    file = Open("file", MODE_OLDFILE);
    NUMBER(UnGetC(file, 'x'));
    NUMBER(FGetC(file));
    FGetC(file);
    FGetC(file);
    NUMBER(UnGetC(file, 'x'));
    NUMBER(UnGetC(file, -1));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    Close(file);
}

static void links(void)
{
    struct DevProc *proc = GetDeviceProc("", NULL);
    BPTR lock = Lock("", SHARED_LOCK);

    printf("links\n");
    MakeLink("soft", (LONG)"file", LINK_SOFT);
    MakeLink("softdir", (LONG)"dir", LINK_SOFT);
    MakeLink("abs", (LONG)"RAM:some/where", LINK_SOFT);
#define LINK(path, size) (memset(text, 0, 200), \
    NUMBER(ReadLink(proc->dvp_Port, lock, path, text, size)), \
    printf("    \"%s\"\n", text))
    LINK("soft", 200);
    LINK("abs", 200);
    LINK("abs", 14);
    LINK("abs", 13);
    LINK("abs", 5);
    LINK("softdir/inside", 200);
    MakeLink("dir/deep", (LONG)"inside", LINK_SOFT);
    LINK("dir/deep", 200);
    LINK("dir/deep/more", 200);
    LINK("softdir/deep", 200);
    DeleteFile("dir/deep");
    LINK("dir/inside", 200);
    LINK("file", 200);
    LINK("none", 200);
    DeleteFile("soft");
    DeleteFile("softdir");
    DeleteFile("abs");
    UnLock(lock);
    FreeDeviceProc(proc);
}

/* A file that is open exclusively, by its other names and in a listing. */
static void other_ways(void)
{
    static struct FileInfoBlock *fib;
    static struct AnchorPath *anchor;
    BPTR held, other, old;
    LONG found = 0, code;

    fib = AllocDosObject(DOS_FIB, NULL);
    anchor = AllocVec(sizeof *anchor + 200, MEMF_CLEAR);
    printf("other ways to a file\n");
    MakeLink("soft", (LONG)"file", LINK_SOFT);
    other = Lock("file", SHARED_LOCK);
    NUMBER(MakeLink("hard", other, LINK_HARD));
    UnLock(other);
    held = Open("file", MODE_NEWFILE);
    NUMBER(ExamineFH(held, fib));
    printf("    %s\n", fib->fib_FileName);
    if ((other = POINTER(Lock("soft", SHARED_LOCK))))
        UnLock(other);
    if ((other = POINTER(Open("soft", MODE_OLDFILE))))
        Close(other);
    if ((other = POINTER(Open("soft", MODE_NEWFILE))))
        Close(other);
    if ((other = POINTER(Open("hard", MODE_OLDFILE))))
        Close(other);
    if ((other = POINTER(Open("hard", MODE_NEWFILE))))
        Close(other);
    anchor->ap_Strlen = 200;
    for (code = MatchFirst("#?", anchor); code == 0; code = MatchNext(anchor))
        found++;
    MatchEnd(anchor);
    NUMBER(found);
    NUMBER(code);
    NUMBER(Rename("soft", "soft2"));
    NUMBER(DeleteFile("soft2"));
    NUMBER(DeleteFile("hard"));
    Write(held, "content", 7);
    Close(held);
    DeleteFile("hard");

    printf("a renamed current directory\n");
    old = CurrentDir(other = Lock("dir", SHARED_LOCK));
    NUMBER(Rename("/dir", "/dir9"));
    if ((held = POINTER(Open("inside", MODE_OLDFILE))))
        Close(held);
    NUMBER(NameFromLock(other, text, 200) != 0);
    printf("    %s\n", FilePart(text));
    NUMBER(Rename("/dir9", "/dir"));
    UnLock(CurrentDir(old));

    printf("ReadItem\n");
    make("items", "word next\nmore\n");
    held = Open("items", MODE_OLDFILE);
    old = SelectInput(held);
    NUMBER(ReadItem(text, 200, NULL));
    printf("    \"%s\"\n", text);
    NUMBER(UnGetC(held, -1));
    NUMBER(FGetC(held));
    NUMBER(FGetC(held));
    NUMBER(UnGetC(held, 'N'));
    NUMBER(ReadItem(text, 200, NULL));
    printf("    \"%s\"\n", text);
    NUMBER(FGetC(held));
    SelectInput(old);
    Close(held);
    DeleteFile("items");
    FreeVec(anchor);
    FreeDosObject(DOS_FIB, fib);
}

static void others(void)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    struct CommandLineInterface *cli = Cli();
    struct DevProc *proc;
    LONG code;

    printf("texts\n");
#define FAULT(code, header, size) (memset(text, 0, 200), \
    result = Fault(code, header, text, size), \
    printf("  Fault(%s, %s, text, %s): %ld\n    \"%s\"\n", #code, #header, #size, result, text))
    FAULT(205, 0, 100);
    FAULT(205, "head", 100);
    FAULT(205, "", 100);
    FAULT(205, 0, 10);
    FAULT(205, "head", 10);
    FAULT(205, 0, 17);
    FAULT(205, 0, 1);
    FAULT(0, 0, 100);
    FAULT(0, "head", 100);
    FAULT(999, 0, 100);
    FAULT(999, "head", 100);
    FAULT(-5, 0, 100);
    for (code = -20; code < 400; code++)
        if (Fault(code, NULL, text, 100) && strncmp(text, "Error ", 6))
            printf("  %ld: \"%s\"\n", code, text);
    printf("patterns\n");
    NUMBER(ParsePattern("a#?", text, 40));
    NUMBER(ParsePattern("a", text, 40));
    NUMBER(ParsePattern("", text, 40));
    NUMBER(ParsePattern("a#?b", text, 3));
    NUMBER(ParsePattern("(a", text, 40));
    NUMBER(ParsePatternNoCase("a#?", text, 40));
    NUMBER(ParsePatternNoCase("a", text, 40));
    printf("GetDeviceProc\n");
#define PROC(name) (proc = (struct DevProc *)POINTER(GetDeviceProc(name, NULL)), \
    proc ? FreeDeviceProc(proc) : (void)0)
    PROC("dir");
    PROC(":dir");
    PROC("");
    PROC("SYS:");
    PROC("C:Dir");
    PROC("NoSuchVolume:");
    printf("processes\n");
    NUMBER(MaxCli() >= me->pr_TaskNum);
    NUMBER(me->pr_TaskNum > 0);
    NUMBER(FindCliProc(me->pr_TaskNum) == me);
    POINTER(FindCliProc(0));
    POINTER(FindCliProc(99));
    POINTER(FindCliProc(-1));
    NUMBER(cli != NULL);
}

static struct Task *parent;
static BPTR theirs;
static volatile LONG number;

/* A CLI process of its own, which keeps a record locked for a while. */
static void child(void)
{
    number = ((struct Process *)FindTask(NULL))->pr_TaskNum;
    LockRecord(theirs, 0, 4, REC_EXCLUSIVE_IMMED, 0);
    Signal(parent, SIGBREAKF_CTRL_F);
    Delay(10);
    UnLockRecord(theirs, 0, 4);
    Wait(SIGBREAKF_CTRL_F);
    Forbid();
    Signal(parent, SIGBREAKF_CTRL_F);
}

static void two_processes(struct Process *me)
{
    BPTR mine;
    struct Process *other;
    struct DateStamp before, after;

    printf("two processes\n");
    make("record", "content");
    parent = &me->pr_Task;
    mine = Open("record", MODE_OLDFILE);
    theirs = Open("record", MODE_OLDFILE);
    SetSignal(0, SIGBREAKF_CTRL_F);
    other = CreateNewProcTags(NP_Entry, (ULONG)child, NP_Cli, TRUE,
        NP_Name, (ULONG)"doscalls child", TAG_DONE);
    if (other) {
        Wait(SIGBREAKF_CTRL_F);
        NUMBER(number > me->pr_TaskNum);
        NUMBER(MaxCli() >= number);
        NUMBER(FindCliProc(number) == other);
        NUMBER(LockRecord(mine, 0, 4, REC_EXCLUSIVE, 2));
        NUMBER(LockRecord(mine, 0, 4, REC_EXCLUSIVE, 200));
        DateStamp(&before);
        Delay(25);
        DateStamp(&after);
        NUMBER((after.ds_Minute - before.ds_Minute) * 3000
            + after.ds_Tick - before.ds_Tick >= 20);
        NUMBER(UnLockRecord(mine, 0, 4) != 0);
        Signal(&other->pr_Task, SIGBREAKF_CTRL_F);
        Wait(SIGBREAKF_CTRL_F);
        Delay(5);
        POINTER(FindCliProc(number));
    }
    Close(mine);
    Close(theirs);
    DeleteFile("record");
}

int main(int argc, char **argv)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    BPTR base, work, old, file;

    if (argc < 2)
        return 0;
    setvbuf(stdout, NULL, _IOLBF, 256);
    me->pr_WindowPtr = (APTR)-1;
    base = Lock(argv[1], SHARED_LOCK);
    if (!base) {
        printf("no %s: %ld\n", argv[1], IoErr());
        return 10;
    }
    old = CurrentDir(base);
    work = CreateDir("doscalls");
    if (!work) {
        printf("no directory: %ld\n", IoErr());
        CurrentDir(old);
        UnLock(base);
        return 10;
    }
    UnLock(work);
    work = Lock("doscalls", SHARED_LOCK);
    CurrentDir(work);
    make("file", "content");
    UnLock(CreateDir("dir"));
    UnLock(CreateDir("empty"));
    file = Open("dir/inside", MODE_NEWFILE);
    Close(file);
    held_files();
    held_dirs();
    protection();
    records();
    positions();
    links();
    other_ways();
    others();
    two_processes(me);
    SetProtection("file", 0);
    DeleteFile("file");
    DeleteFile("file2");
    DeleteFile("dir/inside");
    DeleteFile("dir");
    DeleteFile("empty");
    CurrentDir(base);
    UnLock(work);
    printf("the end\n");
    NUMBER(DeleteFile("doscalls"));
    CurrentDir(old);
    UnLock(base);
    return 0;
}

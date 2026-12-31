/*
 * What IoErr() is after each dos.library call:
 *
 *   ioerrs DF0:
 *
 * IoErr() is set to 77 before every call. Each line has the call, its result
 * (yes or no for a pointer) and IoErr() after it: 77 is a call that leaves it
 * alone. Everything happens in a new directory "ioerrs" on the volume, which is
 * removed again.
 */
#include <exec/types.h>
#include <exec/memory.h>
#include <dos/dos.h>
#include <dos/dosasl.h>
#include <dos/dosextens.h>
#include <dos/exall.h>
#include <dos/notify.h>
#include <dos/record.h>
#include <dos/rdargs.h>
#include <dos/stdio.h>
#include <dos/var.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* As a number, and as yes or no for one that differs between runs. */
#define NUMBER(call) (SetIoErr(77), result = (LONG)(call), error = IoErr(), \
    printf("%s: %ld, IoErr %ld\n", #call, result, error), result)
#define POINTER(call) (SetIoErr(77), result = (LONG)(call), error = IoErr(), \
    printf("%s: %s, IoErr %ld\n", #call, result ? "yes" : "no", error), result)
#define NOTHING(call) (SetIoErr(77), (void)(call), error = IoErr(), \
    printf("%s: IoErr %ld\n", #call, error))

static LONG result, error;
static struct FileInfoBlock *fib;
static struct InfoData *info;
static UBYTE text[256];

static void locks(void)
{
    BPTR dir, lock, copy, old, parent;

    printf("-- locks\n");
    dir = POINTER(CreateDir("dir"));
    POINTER(Lock("dir", SHARED_LOCK));
    NOTHING(UnLock(dir));
    POINTER(CreateDir("dir"));
    POINTER(CreateDir("none/dir"));
    POINTER(Lock("none", SHARED_LOCK));
    POINTER(Lock("none/none", SHARED_LOCK));
    POINTER(Lock("NoSuchVolume:x", SHARED_LOCK));
    lock = POINTER(Lock("dir", SHARED_LOCK));
    POINTER(Lock("dir", EXCLUSIVE_LOCK));
    copy = POINTER(DupLock(lock));
    POINTER(DupLock(0));
    NUMBER(SameLock(lock, copy));
    NOTHING(UnLock(copy));
    NOTHING(UnLock(0));
    parent = POINTER(ParentDir(lock));
    NUMBER(SameLock(lock, parent));
    UnLock(parent);
    copy = Lock(":", SHARED_LOCK);
    POINTER(ParentDir(copy));
    UnLock(copy);
    NUMBER(Examine(lock, fib));
    NUMBER(ExNext(lock, fib));
    NUMBER(Info(lock, info));
    NUMBER(NameFromLock(lock, text, 256));
    NUMBER(NameFromLock(lock, text, 3));
    SetIoErr(77);
    old = CurrentDir(lock);
    error = IoErr();
    CurrentDir(old);
    printf("CurrentDir(lock): IoErr %ld\n", error);
    NUMBER(GetCurrentDirName(text, 256));
    NUMBER(ChangeMode(CHANGE_LOCK, lock, EXCLUSIVE_LOCK));
    UnLock(lock);
}

static void files(void)
{
    BPTR file, lock, other;

    printf("-- files\n");
    POINTER(Open("none", MODE_OLDFILE));
    POINTER(Open("none/none", MODE_NEWFILE));
    POINTER(Open("dir", MODE_OLDFILE));
    POINTER(Open("dir", MODE_NEWFILE));
    POINTER(Open("NoSuchVolume:x", MODE_OLDFILE));
    POINTER(Open("NoSuchVolume:x", MODE_NEWFILE));
    file = POINTER(Open("file", MODE_NEWFILE));
    POINTER(Open("file", MODE_OLDFILE));
    NUMBER(Write(file, "0123456789", 10));
    NUMBER(Write(file, "x", 0));
    NUMBER(Close(file));
    NUMBER(Close(0));
    file = POINTER(Open("file", MODE_OLDFILE));
    NUMBER(Read(file, text, 4));
    NUMBER(Read(file, text, 0));
    NUMBER(Read(file, text, 100));
    NUMBER(Read(file, text, 100));
    NUMBER(Seek(file, 2, OFFSET_BEGINNING));
    NUMBER(Seek(file, 100, OFFSET_BEGINNING));
    NUMBER(Seek(file, -1, OFFSET_BEGINNING));
    NUMBER(Seek(file, 0, 5));
    NUMBER(IsInteractive(file));
    NUMBER(ExamineFH(file, fib));
    NUMBER(NameFromFH(file, text, 256));
    lock = POINTER(DupLockFromFH(file));
    UnLock(lock);
    lock = POINTER(ParentOfFH(file));
    UnLock(lock);
    NUMBER(Flush(file));
    NUMBER(SetMode(file, 0));
    NUMBER(LockRecord(file, 0, 4, REC_EXCLUSIVE_IMMED, 0));
    NUMBER(UnLockRecord(file, 0, 4));
    NUMBER(UnLockRecord(file, 0, 4));
    NUMBER(ChangeMode(CHANGE_FH, file, MODE_READWRITE));
    NUMBER(Close(file));
    file = POINTER(Open("rw", MODE_READWRITE));
    NUMBER(SetFileSize(file, 20, OFFSET_BEGINNING));
    NUMBER(SetFileSize(file, -1, OFFSET_BEGINNING));
    NUMBER(Close(file));
    lock = Lock("file", SHARED_LOCK);
    other = POINTER(OpenFromLock(lock));
    Close(other);
    lock = Lock("dir", SHARED_LOCK);
    if (!POINTER(OpenFromLock(lock)))
        UnLock(lock);
}

static void buffered(void)
{
    BPTR file;
    LONG values[1] = { 5 };

    printf("-- buffered\n");
    file = Open("lines", MODE_NEWFILE);
    NUMBER(FPutC(file, 'a'));
    NUMBER(FPuts(file, "bc\n"));
    NUMBER(FWrite(file, "defgh\n", 2, 3));
    NUMBER(VFPrintf(file, "%ld\n", values));
    NOTHING(VFWritef(file, "%N*N", values));
    NUMBER(Flush(file));
    NUMBER(SetVBuf(file, NULL, BUF_FULL, 512));
    Close(file);
    file = Open("lines", MODE_OLDFILE);
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(UnGetC(file, -1));
    POINTER(FGets(file, text, 100));
    NUMBER(FRead(file, text, 2, 3));
    NUMBER(FRead(file, text, 1, 100));
    NUMBER(FRead(file, text, 1, 100));
    NUMBER(FGetC(file));
    POINTER(FGets(file, text, 100));
    NUMBER(Seek(file, 0, OFFSET_BEGINNING));
    NUMBER(FGetC(file));
    Close(file);
}

static void names(void)
{
    struct DateStamp date = { 5000, 100, 50 };
    BPTR lock;

    printf("-- names\n");
    NUMBER(SetProtection("file", FIBF_ARCHIVE));
    NUMBER(SetProtection("none", 0));
    NUMBER(SetProtection("file", 0));
    NUMBER(SetComment("file", "comment"));
    NUMBER(SetComment("none", "comment"));
    NUMBER(SetFileDate("file", &date));
    NUMBER(SetFileDate("none", &date));
    NUMBER(SetProtection("NoSuchVolume:x", 0));
    NUMBER(Rename("file", "file2"));
    NUMBER(Rename("none", "file3"));
    NUMBER(Rename("file2", "dir"));
    NUMBER(Rename("file2", "none/file"));
    NUMBER(Rename("NoSuchVolume:x", "file3"));
    NUMBER(Rename("file2", "NoSuchVolume:x"));
    NUMBER(Rename("file2", "file"));
    NUMBER(MakeLink("soft", (LONG)"file", TRUE));
    lock = Lock("file", SHARED_LOCK);
    NUMBER(MakeLink("hard", lock, FALSE));
    UnLock(lock);
    lock = POINTER(Lock("soft", SHARED_LOCK));
    if (lock)
        UnLock(lock);
    CurrentDir(lock = CurrentDir(0));
    {
        struct DevProc *proc = POINTER(GetDeviceProc("dir", NULL)) ? (struct DevProc *)result : NULL;

        if (proc) {
            NUMBER(ReadLink(proc->dvp_Port, lock, "soft", text, 256));
            NUMBER(ReadLink(proc->dvp_Port, lock, "file", text, 256));
            POINTER(GetDeviceProc("dir", proc));
            NOTHING(FreeDeviceProc(proc));
        }
    }
    POINTER(GetDeviceProc("NoSuchVolume:", NULL));
    printf("DeviceProc(\"file\"): %s\n", DeviceProc("file") ? "yes" : "no");
    POINTER(DeviceProc("NoSuchVolume:"));
    NUMBER(IsFileSystem("SYS:"));
    NUMBER(IsFileSystem("dir"));
    NUMBER(IsFileSystem("NoSuchVolume:"));
}

static void scans(void)
{
    static ULONG block[(sizeof(struct AnchorPath) + 200) / 4 + 1];
    static ULONG data[256];
    struct AnchorPath *anchor = (struct AnchorPath *)block;
    struct ExAllControl *control;
    BPTR lock;
    int i;

    printf("-- scans\n");
    anchor->ap_Strlen = 200;
    NUMBER(MatchFirst("f#?", anchor));
    NUMBER(MatchNext(anchor));
    NOTHING(MatchEnd(anchor));
    NUMBER(MatchFirst("file", anchor));
    NUMBER(MatchNext(anchor));
    NOTHING(MatchEnd(anchor));
    NUMBER(MatchFirst("none", anchor));
    NOTHING(MatchEnd(anchor));
    NUMBER(MatchFirst("NoSuchVolume:x", anchor));
    NOTHING(MatchEnd(anchor));
    lock = Lock("", SHARED_LOCK);
    Examine(lock, fib);
    SetIoErr(77);
    for (i = 0; ExNext(lock, fib); i++)
        ;
    printf("ExNext() after %d: IoErr %ld\n", i, IoErr());
    control = (struct ExAllControl *)POINTER(AllocDosObject(DOS_EXALLCONTROL, NULL));
    NUMBER(ExAll(lock, (struct ExAllData *)data, sizeof(data), ED_NAME, control));
    if (result)
        NOTHING(ExAllEnd(lock, (struct ExAllData *)data, sizeof(data), ED_NAME, control));
    NOTHING(FreeDosObject(DOS_EXALLCONTROL, control));
    UnLock(lock);
}

static void others(void)
{
    static struct NotifyRequest notify;
    struct DosList *list;
    struct RDArgs *args;
    struct DateTime when;
    LONG values[2] = { 0, 0 };
    BPTR seg;
    UBYTE pattern[40];

    printf("-- others\n");
    POINTER(LoadSeg("none"));
    POINTER(LoadSeg("file"));
    POINTER(LoadSeg("NoSuchVolume:x"));
    seg = POINTER(LoadSeg("PROGDIR:ioerrs"));
    NOTHING(UnLoadSeg(seg));
    NUMBER(SetVar("ioerrs", "value", 5, GVF_LOCAL_ONLY));
    NUMBER(GetVar("ioerrs", text, 100, GVF_LOCAL_ONLY));
    NUMBER(GetVar("ioerrsnone", text, 100, GVF_LOCAL_ONLY));
    POINTER(FindVar("ioerrs", LV_VAR));
    POINTER(FindVar("ioerrsnone", LV_VAR));
    NUMBER(DeleteVar("ioerrs", GVF_LOCAL_ONLY));
    notify.nr_Name = "file";
    notify.nr_Flags = NRF_SEND_SIGNAL;
    notify.nr_stuff.nr_Signal.nr_Task = FindTask(NULL);
    notify.nr_stuff.nr_Signal.nr_SignalNum = SIGBREAKB_CTRL_F;
    NUMBER(StartNotify(&notify));
    NOTHING(EndNotify(&notify));
    list = (struct DosList *)POINTER(LockDosList(LDF_ALL | LDF_READ));
    POINTER(FindDosEntry(list, "SYS", LDF_ASSIGNS));
    POINTER(FindDosEntry(list, "NoSuchVolume", LDF_ALL));
    POINTER(NextDosEntry(list, LDF_ALL));
    NOTHING(UnLockDosList(LDF_ALL | LDF_READ));
    NUMBER(AssignLock("ioerrs", Lock("dir", SHARED_LOCK)));
    NUMBER(AssignLock("ioerrs", 0));
    NUMBER(AssignLock("ioerrs", 0));
    POINTER(Input());
    POINTER(Output());
    POINTER(Cli());
    POINTER(GetProgramDir());
    NUMBER(GetProgramName(text, 100));
    NUMBER(GetPrompt(text, 100));
    POINTER(GetArgStr());
    NOTHING(DateStamp(&when.dat_Stamp));
    NOTHING(Delay(1));
    POINTER(FilePart("a/b"));
    POINTER(PathPart("a/b"));
    strcpy((char *)text, "a");
    NUMBER(AddPart(text, "b", 100));
    NUMBER(AddPart(text, "b", 3));
    NUMBER(SplitName("a/b", '/', text, 0, 100));
    NUMBER(ParsePattern("a#?", pattern, 40));
    NUMBER(ParsePattern("a", pattern, 40));
    NUMBER(ParsePattern("a#?", pattern, 2));
    NUMBER(MatchPattern(pattern, "b"));
    when.dat_Format = FORMAT_DOS;
    when.dat_Flags = 0;
    when.dat_StrDay = NULL;
    when.dat_StrDate = text;
    when.dat_StrTime = NULL;
    NUMBER(DateToStr(&when));
    when.dat_StrDate = (STRPTR)"nonsense";
    NUMBER(StrToDate(&when));
    NUMBER(StrToLong("12", values));
    NUMBER(StrToLong("x", values));
    NUMBER(Fault(205, NULL, text, 100));
    NUMBER(CheckSignal(0));
    args = (struct RDArgs *)AllocDosObject(DOS_RDARGS, NULL);
    args->RDA_Source.CS_Buffer = "word\n";
    args->RDA_Source.CS_Length = 5;
    args->RDA_Flags = RDAF_NOPROMPT;
    POINTER(ReadArgs("NAME", values, args));
    NOTHING(FreeArgs(args));
    args->RDA_Source.CS_CurChr = 0;
    args->RDA_Source.CS_Buffer = "\n";
    args->RDA_Source.CS_Length = 1;
    POINTER(ReadArgs("NAME/A", values, args));
    FreeDosObject(DOS_RDARGS, args);
    POINTER(FindSegment("nosegment", NULL, 0));
    NUMBER(MaxCli() > 0);
}

/* This program as a command that ends with a result and an IoErr(). */
static void command(const char *end)
{
    char line[300];
    LONG code;

    if (!NameFromLock(GetProgramDir(), line, 200))
        return;
    AddPart(line, "ioerrs", 200);
    strcat(line, " exit ");
    strcat(line, end);
    SetIoErr(77);
    code = SystemTagList(line, NULL);
    error = IoErr();
    printf("SystemTagList(exit %s): %ld, IoErr %ld\n", end, code, error);
    SetIoErr(77);
    code = Execute(line, 0, 0);
    error = IoErr();
    printf("Execute(exit %s): %ld, IoErr %ld\n", end, code, error);
}

static void commands(void)
{
    printf("-- commands\n");
    fflush(stdout);
    command("0 0");
    command("0 99");
    command("5 99");
    command("10 0");
    command("20 205");
    command("0 99 >NIL:");
    command("5 99 >NIL:");
    command("20 205 >NIL:");
}

/* Handles, names and variables of other kinds than a file's. */
static void kinds(void)
{
    static struct AnchorPath more;
    BPTR nil, console;

    printf("-- kinds\n");
    Close(Open("kind1", MODE_NEWFILE));
    Close(Open("kind2", MODE_NEWFILE));
    NUMBER(MatchFirst("kind#?", &more));
    NUMBER(MatchNext(&more));
    NUMBER(MatchNext(&more));
    NOTHING(MatchEnd(&more));
    DeleteFile("kind1");
    DeleteFile("kind2");
    /* Not the calls that crash for NIL:, such as ExamineFH(). */
    nil = Open("NIL:", MODE_OLDFILE);
    POINTER(DupLockFromFH(nil));
    POINTER(ParentOfFH(nil));
    Close(nil);
    console = Open("CON:0/0/300/50/x", MODE_OLDFILE);
    if (console) {
        POINTER(DupLockFromFH(console));
        POINTER(ParentOfFH(console));
        NUMBER(ExamineFH(console, fib));
        NUMBER(ChangeMode(CHANGE_FH, console, MODE_OLDFILE));
        NUMBER(LockRecord(console, 0, 4, REC_EXCLUSIVE, 0));
        NUMBER(UnLockRecord(console, 0, 4));
        Close(console);
    }
    NUMBER(IsFileSystem("CON:"));
    NUMBER(IsFileSystem("RAW:"));
    NUMBER(IsFileSystem("NIL:"));
    NUMBER(IsFileSystem("*"));
    SetVar("ioerrs", "one\ntwo\n", 8, GVF_LOCAL_ONLY);
    NUMBER(GetVar("ioerrs", text, 100, GVF_LOCAL_ONLY));
    NUMBER(GetVar("ioerrs", text, 100, GVF_LOCAL_ONLY | GVF_BINARY_VAR));
    NUMBER(GetVar("ioerrs", text, 3, GVF_LOCAL_ONLY));
    NUMBER(GetVar("ioerrs", text, 3, GVF_LOCAL_ONLY | GVF_BINARY_VAR));
    DeleteVar("ioerrs", GVF_LOCAL_ONLY);
    SetVar("ioerrs", "one\ntwo\n", 8, GVF_GLOBAL_ONLY);
    NUMBER(GetVar("ioerrs", text, 100, GVF_GLOBAL_ONLY));
    NUMBER(GetVar("ioerrs", text, 100, GVF_GLOBAL_ONLY | GVF_BINARY_VAR));
    NUMBER(GetVar("ioerrs", text, 3, GVF_GLOBAL_ONLY));
    DeleteVar("ioerrs", GVF_GLOBAL_ONLY);
}

static void removal(void)
{
    BPTR file = Open("dir/inside", MODE_NEWFILE);

    printf("-- removal\n");
    NUMBER(DeleteFile("none"));
    NUMBER(DeleteFile("NoSuchVolume:x"));
    NUMBER(DeleteFile("dir"));
    NUMBER(DeleteFile("dir/inside"));
    Close(file);
    NUMBER(DeleteFile("dir/inside"));
    NUMBER(DeleteFile("dir"));
    SetProtection("file", FIBF_DELETE);
    NUMBER(DeleteFile("file"));
    SetProtection("file", 0);
    DeleteFile("soft");
    DeleteFile("hard");
    DeleteFile("rw");
    DeleteFile("lines");
    NUMBER(DeleteFile("file"));
}

int main(int argc, char **argv)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    BPTR base, work, old;

    if (argc < 2)
        return 0;
    if (argc == 4 && !strcmp(argv[1], "exit")) {
        SetIoErr(atoi(argv[3]));
        return atoi(argv[2]);
    }
    me->pr_WindowPtr = (APTR)-1;
    fib = AllocDosObject(DOS_FIB, NULL);
    info = AllocMem(sizeof(*info), MEMF_CLEAR);
    base = Lock(argv[1], SHARED_LOCK);
    if (!base) {
        printf("no %s: %ld\n", argv[1], IoErr());
        return 10;
    }
    old = CurrentDir(base);
    work = CreateDir("ioerrs");
    if (!work) {
        printf("no directory: %ld\n", IoErr());
        CurrentDir(old);
        UnLock(base);
        return 10;
    }
    /* Not exclusively, as CreateDir() has it. */
    UnLock(work);
    work = Lock("ioerrs", SHARED_LOCK);
    CurrentDir(work);
    locks();
    files();
    buffered();
    names();
    scans();
    others();
    commands();
    kinds();
    removal();
    CurrentDir(base);
    UnLock(work);
    NUMBER(DeleteFile("ioerrs"));
    CurrentDir(old);
    UnLock(base);
    FreeMem(info, sizeof(*info));
    FreeDosObject(DOS_FIB, fib);
    return 0;
}

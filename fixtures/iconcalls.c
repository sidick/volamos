/* iconcalls: which packets icon.library sends to a handler to read, write and
 * delete icons, and what it makes of the answers (issue #792).
 *
 * As packetcalls, the program is the handler too, of a device "HtDev" and a
 * volume "HtVol". It keeps the files in memory: a name with "none" in it can't be
 * made, one with "full" can't be written, and closing one with "quiet" gets 0 for an
 * answer. main() prints each call, its result,
 * IoErr() (77 if the call left it alone), and the packets it took, reads or writes
 * that follow one another as one.
 *
 * With `on VOLUME:` it does the same to icons there instead, and with `dos` it calls
 * ReadItem(), Rename() and IsFileSystem() on the handler's volume.
 *
 * Built with m68k-amigaos-gcc by build_testhandler.sh. The output on a real
 * Kickstart 3.1 is what tests/handler_icons_e2e.rs expects. */
#include "packetlog.h"
#include <workbench/workbench.h>
#include <proto/icon.h>

struct Library *IconBase;

static struct DosList *volume;
static struct FileLock locks[64] __attribute__((aligned(4)));
static LONG lock_count;
static volatile LONG sys; /* there is a directory "Sys" */

#define FILES 16
static struct File {
    char name[48];
    LONG type, protection, size;
    UBYTE data[6000];
} files[FILES] = {
    {"", 2, 0, 0},           {"dir", 2, 0, 0},           {"tool", -3, 0, 100},
    {"project", -3, 2, 100}, {"bad.info", -3, 0, 100},   {"empty.info", -3, 0, 0},
    {"folder.info", 2, 0, 0}, {"cut.info", -3, 0, 100},
    {"damaged", -3, 0, 100}, {"damaged.info", -3, 0, 100},
};
static LONG position[FILES + 1];

static LONG same(const char *a, const char *b)
{
    while (*a && (*a | 32) == (*b | 32))
        a++, b++;
    return *a == *b;
}

static struct File *find_file(LONG bstr, LONG make)
{
    char name[48], *path = name;
    LONG i;
    name_of(name, bstr);
    if (strchr(name, ':'))
        path = strchr(name, ':') + 1;
    for (i = 0; i < FILES; i++)
        if (files[i].type && same(files[i].name, path))
            return &files[i];
    if (!make || strstr(path, "none") || (strchr(path, '/') && !strstr(path, "dir/") && !(sys && strstr(path, "ys/"))))
        return NULL;
    for (i = 0; files[i].type; i++)
        ;
    strcpy(files[i].name, path);
    files[i].type = -3;
    return &files[i];
}

static LONG new_lock(struct File *file, LONG access)
{
    struct FileLock *l = &locks[lock_count++ & 63];
    l->fl_Key = lock_count;
    l->fl_Access = access;
    l->fl_Task = port;
    l->fl_Volume = MKBADDR(volume);
    l->fl_Link = (BPTR)file;
    return MKBADDR(l);
}

static LONG last_type;
#ifdef SIZES
static char sizes[4000], *next_size = sizes;
#endif

static void record(struct DosPacket *p)
{
    LONG transfer = p->dp_Type == ACTION_READ || p->dp_Type == ACTION_WRITE;
#ifdef SIZES
    if (transfer)
        next_size = put_number(put(next_size, " "), p->dp_Arg3);
#endif
    if (transfer && count && last_type == p->dp_Type)
        return;
    last_type = p->dp_Type;
    log_packet(p);
    if (transfer)
        put_number(put(entries[count - 1].text, p->dp_Type == ACTION_READ ? "READ file" : "WRITE file"), p->dp_Arg1);
}

static void serve(void)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    LONG running = 1;
    port = &me->pr_MsgPort;
    while (running) {
        struct DosPacket *p;
        struct File *file;
        LONG res1 = DOSTRUE, res2 = 0, n;
        WaitPort((struct MsgPort *)port);
        p = (struct DosPacket *)GetMsg((struct MsgPort *)port)->mn_Node.ln_Name;
        if (p->dp_Type != ACTION_QUIT)
            record(p);
        switch (p->dp_Type) {
        case ACTION_QUIT:
            running = 0;
            break;
        case ACTION_LOCATE_OBJECT:
            file = find_file(p->dp_Arg2, 0);
            res1 = file ? new_lock(file, p->dp_Arg3) : 0;
            res2 = file ? 0 : ERROR_OBJECT_NOT_FOUND;
            break;
        case ACTION_CREATE_DIR:
            file = find_file(p->dp_Arg2, 1);
            res1 = file ? new_lock(file, EXCLUSIVE_LOCK) : 0;
            res2 = file ? 0 : ERROR_OBJECT_NOT_FOUND;
            if (file)
                file->type = 2;
            break;
        case ACTION_COPY_DIR:
            res1 = new_lock((struct File *)((struct FileLock *)BADDR(p->dp_Arg1))->fl_Link, SHARED_LOCK);
            break;
        case ACTION_PARENT:
            file = (struct File *)((struct FileLock *)BADDR(p->dp_Arg1))->fl_Link;
            res1 = file == files ? 0 : new_lock(files, SHARED_LOCK);
            break;
        case ACTION_DELETE_OBJECT:
            file = find_file(p->dp_Arg2, 0);
            if (file)
                file->type = 0;
            res1 = file ? DOSTRUE : DOSFALSE;
            res2 = file ? 0 : ERROR_OBJECT_NOT_FOUND;
            break;
        case ACTION_EXAMINE_OBJECT: {
            struct FileInfoBlock *fib = (struct FileInfoBlock *)BADDR(p->dp_Arg2);
            file = p->dp_Arg1 ? (struct File *)((struct FileLock *)BADDR(p->dp_Arg1))->fl_Link : files;
            fib->fib_DirEntryType = fib->fib_EntryType = file->type;
            fib->fib_Protection = file->protection;
            fib->fib_Size = file->size;
            fib->fib_FileName[0] = 4;
            memcpy(fib->fib_FileName + 1, "name", 4);
            fib->fib_Comment[0] = 0;
            break;
        }
        case ACTION_FINDINPUT:
        case ACTION_FINDOUTPUT:
        case ACTION_FINDUPDATE:
            file = find_file(p->dp_Arg3, p->dp_Type != ACTION_FINDINPUT);
            res1 = DOSFALSE;
            if (!file)
                res2 = ERROR_OBJECT_NOT_FOUND;
            else if (file->type > 0)
                res2 = ERROR_OBJECT_WRONG_TYPE;
            else {
                res1 = DOSTRUE;
                if (p->dp_Type == ACTION_FINDOUTPUT)
                    file->size = 0;
                n = file - files + 1;
                position[n] = 0;
                ((struct FileHandle *)BADDR(p->dp_Arg1))->fh_Arg1 = n;
            }
            break;
        case ACTION_READ:
            file = &files[p->dp_Arg1 - 1];
            n = file->size - position[p->dp_Arg1];
            res1 = p->dp_Arg3 < n ? p->dp_Arg3 : n;
            CopyMem(file->data + position[p->dp_Arg1], (APTR)p->dp_Arg2, res1);
            position[p->dp_Arg1] += res1;
            break;
        case ACTION_WRITE:
            file = &files[p->dp_Arg1 - 1];
            n = position[p->dp_Arg1];
            if (strstr(file->name, "full") || n + p->dp_Arg3 > sizeof(file->data)) {
                res1 = -1;
                res2 = ERROR_FILE_NOT_OBJECT; /* one with no requester */
                break;
            }
            CopyMem((APTR)p->dp_Arg2, file->data + n, p->dp_Arg3);
            res1 = p->dp_Arg3;
            position[p->dp_Arg1] = file->size = n + res1;
            break;
        case ACTION_SEEK:
            n = position[p->dp_Arg1];
            position[p->dp_Arg1] = p->dp_Arg2 + (p->dp_Arg3 == OFFSET_CURRENT ? n
                                                 : p->dp_Arg3 == OFFSET_END ? files[p->dp_Arg1 - 1].size
                                                                            : 0);
            res1 = n;
            break;
        case ACTION_END:
            /* Nothing to say. */
            if (strstr(files[p->dp_Arg1 - 1].name, "quiet"))
                res1 = 0;
            break;
        case ACTION_FREE_LOCK:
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

static void done(struct DiskObject *icon)
{
#ifdef SIZES
    printf("  sizes%s\n", sizes);
    next_size = sizes;
    *sizes = 0;
#endif
    if (!icon)
        return;
    printf("  type %ld, %ld by %ld\n", (LONG)icon->do_Type, (LONG)icon->do_Gadget.Width,
           (LONG)icon->do_Gadget.Height);
    FreeDiskObject(icon);
}

/* As DO, but the text is what is written here, not what the call is a macro for. */
#define ASKED(call) (SetIoErr(77), result = (LONG)(call), error = IoErr())
#define GET(call) (ASKED(call), done((struct DiskObject *)show(#call, result, error, 'p')))
#define PUT(call) (ASKED(call), show(#call, result, error, 0), done(NULL))

/* Icons on a volume that is there. */
static int on_volume(const char *volume)
{
    struct FileInfoBlock *fib = AllocDosObject(DOS_FIB, NULL);
    struct DiskObject *icon = GetDefDiskObject(WBTOOL);
    LONG result, error;
    BPTR old, root, lock;

    root = Lock(volume, SHARED_LOCK);
    if (!root)
        return 20;
    old = CurrentDir(root);
    lock = CreateDir("dir");
    UnLock(lock);
    Close(Open("tool", MODE_NEWFILE));
    Close(Open("project", MODE_NEWFILE));
    SetProtection("project", 2);
    PUT(PutDiskObject("dir/new", icon));
    lock = Lock("dir/new.info", SHARED_LOCK);
    Examine(lock, fib);
    UnLock(lock);
    printf("  protection %ld\n", fib->fib_Protection);
    GET(GetDiskObject("dir/new"));
    PUT(PutDiskObject("dir/new", icon));
    GET(GetDiskObjectNew("dir/new"));
    PUT(PutDiskObject("nodir/new", icon));
    GET(GetDiskObject("nothing"));
    GET(GetDiskObjectNew("nothing"));
    GET(GetDiskObjectNew("tool"));
    GET(GetDiskObjectNew("project"));
    GET(GetDiskObjectNew("dir"));
    GET(GetDiskObjectNew(volume));
    lock = CreateDir("taken");
    UnLock(CreateDir("taken/sub"));
    GET(GetDiskObjectNew("taken/sub"));
    UnLock(lock);
    DeleteFile("taken/sub");
    DeleteFile("taken");
    PUT(DeleteDiskObject("dir/new"));
    PUT(DeleteDiskObject("dir/new"));
    DeleteFile("tool");
    DeleteFile("project");
    PUT(DeleteFile("dir"));
    CurrentDir(old);
    UnLock(root);
    FreeDosObject(DOS_FIB, fib);
    return 0;
}

static void item(struct CSource *source)
{
    char text[40];
    LONG kind, error;
    SetIoErr(77);
    kind = ReadItem(text, sizeof(text), source);
    error = IoErr();
    printf("ReadItem: %ld, IoErr %ld '%s'\n", kind, error, kind > 0 ? text : "");
}

/* Without the packets: real ones read more at a time. */
static void dos_calls(void)
{
    static const char words[] = "one \"two words\" three=four\nfive";
    static const char *const texts[] = {
        "a=b\n", "a = b\n", "=b\n", "a==b\n", "\"a\"=b\n", "\"a\" =b\n", "a =b\n", "a= b\n", "a;b\n",
    };
    LONG result, error, i, n;
    BPTR file = Open("HTDEV:words", MODE_NEWFILE), old;
    Write(file, words, sizeof(words) - 1);
    Close(file);
    file = Open("HTDEV:words", MODE_OLDFILE);
    old = SelectInput(file);
    item(NULL);
    item(NULL);
    printf("UnGetC: %ld\n", UnGetC(file, -1));
    printf("FGetC: %ld\n", FGetC(file));
    for (i = 0; i < 6; i++)
        item(NULL);
    printf("FGetC: %ld\n", FGetC(file));
    item(NULL);
    item(NULL);
    SelectInput(old);
    Close(file);
    count = 0;
    for (i = 0; i < sizeof(texts) / sizeof(*texts); i++) {
        struct CSource source;
        source.CS_Buffer = (STRPTR)texts[i];
        source.CS_Length = strlen(texts[i]);
        source.CS_CurChr = 0;
        printf("%s", texts[i]);
        for (n = 0; n < 5; n++) {
            item(&source);
            printf("  at %ld\n", source.CS_CurChr);
        }
    }
    PUT(Rename("HTDEV:tool", "NoSuchVolume:x"));
    PUT(Rename("NoSuchVolume:x", "HTDEV:x"));
    PUT(Rename("HTDEV:tool", "SYS:x"));
    PUT(Rename("SYS:nothing-here", "HTDEV:x"));
    file = Lock("HTDEV:", SHARED_LOCK);
    old = CurrentDir(file);
    PUT(IsFileSystem("*"));
    CurrentDir(old);
    UnLock(file);
}

int main(int argc, char **argv)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    struct DosList *dev = MakeDosEntry("HtDev", DLT_DEVICE);
    struct DiskObject *icon;
    BPTR dir, old, env;
    LONG result, error, i;

    IconBase = OpenLibrary("icon.library", 39);
    if (!IconBase)
        return 20;
    me->pr_WindowPtr = (APTR)-1;
    if (argc == 3)
        return on_volume(argv[2]);
    volume = MakeDosEntry("HtVol", DLT_VOLUME);
    CreateNewProcTags(NP_Entry, (ULONG)serve, NP_StackSize, 8000, NP_Priority, 5, NP_Name,
                      (ULONG)"iconcalls handler", TAG_DONE);
    while (!port)
        Delay(1);
    dev->dol_Task = volume->dol_Task = (struct MsgPort *)port;
    AddDosEntry(dev);
    AddDosEntry(volume);

    if (argc == 2) {
        dos_calls();
        goto end;
    }
    env = Lock("HTDEV:", SHARED_LOCK);
    count = 0;
    DO(AssignLock("ENV", env), 0);
    env = Lock("HTDEV:", SHARED_LOCK);
    count = 0;
    DO(AssignLock("ENVARC", env), 0);

    icon = GetDefDiskObject(WBTOOL);
    count = 0;
    done(NULL);

    /* A name on the device. */
    PUT(PutDiskObject("HTDEV:new", icon));
    GET(GetDiskObject("HTDEV:new"));
    PUT(PutDiskObject("HTDEV:new", icon));
    GET(GetDiskObjectNew("HTDEV:new"));
    /* A picture short. */
    for (i = 0; i < FILES - 1 && !same(files[i].name, "new.info"); i++)
        ;
    CopyMem(files[i].data, files[7].data, 100);
    GET(GetDiskObject("HTDEV:cut"));
    PUT(DeleteDiskObject("HTDEV:new"));
    PUT(DeleteDiskObject("HTDEV:new"));
    GET(GetDiskObject("HTDEV:new"));
    GET(GetDiskObject("HTDEV:bad"));
    GET(GetDiskObject("HTDEV:empty"));
    GET(GetDiskObject("HTDEV:folder"));
    PUT(PutDiskObject("HTDEV:folder", icon));
    PUT(PutDiskObject("HTDEV:none", icon));
    PUT(PutDiskObject("HTDEV:full", icon));
    PUT(PutDiskObject("HTDEV:quiet", icon));
    PUT(DeleteDiskObject("HTDEV:quiet"));
    PUT(PutDiskObject("HTDEV:", icon));
    GET(GetDiskObject("HTDEV:"));
    PUT(DeleteDiskObject("HTDEV:"));

    /* One for an object without. */
    GET(GetDiskObjectNew("HTDEV:tool"));
    GET(GetDiskObjectNew("HTDEV:project"));
    GET(GetDiskObjectNew("HTDEV:dir"));
    GET(GetDiskObjectNew("HTDEV:"));
    GET(GetDiskObjectNew("HTVOL:"));
    GET(GetDiskObjectNew("HTDEV:nothing"));
    GET(GetDiskObjectNew("HTDEV:bad"));
    GET(GetDiskObjectNew("HTDEV:damaged"));

    /* Relative to a directory. */
    dir = Lock("HTDEV:dir", SHARED_LOCK);
    old = CurrentDir(dir);
    count = 0;
    PUT(PutDiskObject("here", icon));
    GET(GetDiskObject("here"));
    GET(GetDiskObjectNew("tool"));
    GET(GetDiskObjectNew(""));
    PUT(DeleteDiskObject("here"));
    CurrentDir(old);
    UnLock(dir);
    count = 0;

    /* The defaults. */
    GET(GetDefDiskObject(WBTOOL));
    PUT(PutDefDiskObject(icon));
    dir = CreateDir("HTDEV:Sys");
    UnLock(dir);
    sys = 1;
    count = 0;
    PUT(PutDefDiskObject(icon));
    AssignLock("ENVARC", 0);
    count = 0;
    PUT(PutDefDiskObject(icon));
    GET(GetDefDiskObject(WBTOOL));
    GET(GetDiskObjectNew("HTDEV:tool"));

    AssignLock("ENV", 0);
end:
    RemDosEntry(dev);
    RemDosEntry(volume);
    DoPkt((struct MsgPort *)port, ACTION_QUIT, 0, 0, 0, 0, 0);
    return 0;
}

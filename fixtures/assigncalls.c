/*
 * The assign calls, one for each argument, on whatever volumes there are:
 *
 *   assigncalls lock FOO A: add FOO B: type FOO:file show FOO
 *
 * lock, add, path and late are AssignLock(), AssignAdd(), AssignPath() and
 * AssignLate() of a name (without its colon) to a directory, rem is
 * RemAssignList(), off is AssignLock(name, 0) and drop is RemDosEntry(). show
 * finds the assign on the device list, type prints a file, new makes one, which
 * lists what GetDeviceProc() gives for a name, proc what DeviceProc() gives,
 * readd takes the assign off the device list and puts it back, dir makes a
 * directory, match is MatchFirst(), scan is that with MatchNext() and the paths,
 * update opens a file with MODE_READWRITE, delete is DeleteFile(), and run has System()
 * run a command line. Each prints what it does and gives.
 */
#include <exec/types.h>
#include <dos/dos.h>
#include <dos/dosasl.h>
#include <dos/dosextens.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <string.h>

static void show_lock(BPTR lock)
{
    char name[256];

    if (!NameFromLock(lock, name, sizeof(name)))
        strcpy(name, "?");
    printf(" %s", name);
}

/* With the volume's name as real C:Assign gets it. */
static void show_assigned(BPTR lock)
{
    struct FileLock *fl = BADDR(lock);
    struct DosList *volume = BADDR(fl->fl_Volume);
    UBYTE *text = volume ? (UBYTE *)BADDR(volume->dol_Name) : (UBYTE *)"";

    show_lock(lock);
    printf(" (on %.*s)", text[0], text + 1);
}

static void show(char *name)
{
    struct DosList *list = LockDosList(LDF_ASSIGNS | LDF_READ);
    struct DosList *entry = FindDosEntry(list, name, LDF_ASSIGNS);
    struct AssignList *more;

    if (!entry) {
        printf(" none");
    } else if (entry->dol_Type != DLT_DIRECTORY) {
        printf(" type %ld '%s'", entry->dol_Type,
               entry->dol_misc.dol_assign.dol_AssignName);
    } else {
        printf(" type %ld", entry->dol_Type);
        show_assigned(entry->dol_Lock);
        for (more = entry->dol_misc.dol_assign.dol_List; more; more = more->al_Next)
            show_assigned(more->al_Lock);
    }
    UnLockDosList(LDF_ASSIGNS | LDF_READ);
}

static void drop(char *name)
{
    struct DosList *list = LockDosList(LDF_ASSIGNS | LDF_WRITE);
    struct DosList *entry = FindDosEntry(list, name, LDF_ASSIGNS);

    printf(" %ld", entry ? (long)RemDosEntry(entry) : 0L);
    UnLockDosList(LDF_ASSIGNS | LDF_WRITE);
}

static void readd(char *name)
{
    struct DosList *list = LockDosList(LDF_ASSIGNS | LDF_WRITE);
    struct DosList *entry = FindDosEntry(list, name, LDF_ASSIGNS);

    if (entry) {
        /* Found again by another scan, where it still is. */
        UnLockDosList(LDF_ASSIGNS | LDF_WRITE);
        list = LockDosList(LDF_ASSIGNS | LDF_WRITE);
        printf(" %ld", (long)RemDosEntry(entry));
    }
    UnLockDosList(LDF_ASSIGNS | LDF_WRITE);
    if (entry)
        printf(" %ld", (long)AddDosEntry(entry));
}

static void proc(char *name)
{
    struct MsgPort *port;

    SetIoErr(77);
    port = (struct MsgPort *)DeviceProc(name);
    if (port)
        show_lock(IoErr());
    else
        printf(" none, IoErr %ld", IoErr());
}

static void dir(char *name)
{
    BPTR lock = CreateDir(name);

    if (lock) {
        /* An exclusive lock is in the way of finding its name. */
        ChangeMode(CHANGE_LOCK, lock, SHARED_LOCK);
        show_lock(lock);
        UnLock(lock);
    } else {
        printf(" error %ld", IoErr());
    }
}

static void match(char *name)
{
    static struct AnchorPath anchor;
    LONG error = MatchFirst(name, &anchor);

    if (error)
        printf(" error %ld", error);
    else
        printf(" '%s'", anchor.ap_Info.fib_FileName);
    MatchEnd(&anchor);
}

static void scan(char *name)
{
    static ULONG block[(sizeof(struct AnchorPath) + 200) / 4 + 1];
    struct AnchorPath *anchor = (struct AnchorPath *)block;
    LONG error;

    anchor->ap_Strlen = 200;
    for (error = MatchFirst(name, anchor); !error; error = MatchNext(anchor))
        printf(" '%s'", anchor->ap_Buf);
    printf(" %ld", error);
    MatchEnd(anchor);
}

static void update(char *name)
{
    char path[256];
    BPTR file = Open(name, MODE_READWRITE);

    if (!file) {
        printf(" error %ld", IoErr());
        return;
    }
    NameFromFH(file, path, sizeof(path));
    printf(" %s", path);
    Close(file);
}

static void which(char *name)
{
    struct DevProc *proc = NULL;

    while ((proc = GetDeviceProc(name, proc)) != NULL) {
        printf(" [flags %ld]", proc->dvp_Flags);
        show_lock(proc->dvp_Lock);
    }
}

static void type(char *name)
{
    char line[80];
    BPTR file = Open(name, MODE_OLDFILE);

    if (!file) {
        printf(" error %ld", IoErr());
        return;
    }
    if (!FGets(file, line, sizeof(line)))
        line[0] = 0;
    line[strcspn(line, "\n")] = 0;
    printf(" '%s'", line);
    Close(file);
}

static void new(char *name)
{
    BPTR file = Open(name, MODE_NEWFILE);

    if (!file) {
        printf(" error %ld", IoErr());
        return;
    }
    FPuts(file, "new\n");
    Close(file);
    printf(" made");
}

int main(int argc, char **argv)
{
    struct Process *self = (struct Process *)FindTask(NULL);
    APTR window = self->pr_WindowPtr;
    int i;

    self->pr_WindowPtr = (APTR)-1; /* no requester for an assign that is gone */
    for (i = 1; i + 1 < argc; i++) {
        char *what = argv[i];
        char *name = argv[++i];
        LONG ok;

        printf("%s %s", what, name);
        if (!strcmp(what, "show")) {
            show(name);
        } else if (!strcmp(what, "drop")) {
            drop(name);
        } else if (!strcmp(what, "readd")) {
            readd(name);
        } else if (!strcmp(what, "proc")) {
            proc(name);
        } else if (!strcmp(what, "dir")) {
            dir(name);
        } else if (!strcmp(what, "match")) {
            match(name);
        } else if (!strcmp(what, "scan")) {
            scan(name);
        } else if (!strcmp(what, "update")) {
            update(name);
        } else if (!strcmp(what, "delete")) {
            printf(" %ld", (long)DeleteFile(name));
        } else if (!strcmp(what, "which")) {
            which(name);
        } else if (!strcmp(what, "type")) {
            type(name);
        } else if (!strcmp(what, "new")) {
            new(name);
        } else if (!strcmp(what, "run")) {
            printf("\n");
            fflush(stdout);
            ok = SystemTagList(name, NULL);
            printf("ran %ld", ok);
        } else if (!strcmp(what, "off")) {
            ok = AssignLock(name, 0);
            printf(" %ld", ok);
        } else if (i + 1 < argc) {
            char *to = argv[++i];
            BPTR lock = 0;

            printf(" %s", to);
            SetIoErr(77);
            if (!strcmp(what, "path")) {
                ok = AssignPath(name, to);
            } else if (!strcmp(what, "late")) {
                ok = AssignLate(name, to);
            } else if (!(lock = Lock(to, SHARED_LOCK))) {
                ok = -2;
            } else {
                SetIoErr(77);
                if (!strcmp(what, "add"))
                    ok = AssignAdd(name, lock);
                else if (!strcmp(what, "rem"))
                    ok = RemAssignList(name, lock);
                else
                    ok = AssignLock(name, lock);
            }
            printf(" %ld", ok);
            if (!ok)
                printf(", IoErr %ld", IoErr());
            if (lock && (!ok || !strcmp(what, "rem")))
                UnLock(lock);
        }
        printf("\n");
        fflush(stdout);
    }
    self->pr_WindowPtr = window;
    return 0;
}

/* doslist: what dos.library's device list calls do (issue #115): the entries a
 * program makes, adds, finds and removes, which names may be on the list
 * twice, and who gets the list when two processes want it. It prints only
 * what does not depend on what else is on the list, so the output on a real
 * Kickstart is the expected one.
 *
 * With the argument `stuck` it wants the list for writing while it has it for
 * reading, and with `freelisted` it frees an entry that is on the list: both
 * are bugs volamos reports. Do not run those on a real system.
 *
 * Built with m68k-amigaos-gcc by build_doslist.sh; the source is the truth,
 * the binary is committed so the tests need no toolchain. */
#include <stdio.h>
#include <string.h>
#include <exec/types.h>
#include <exec/execbase.h>
#include <exec/memory.h>
#include <dos/dos.h>
#include <dos/dosextens.h>
#include <dos/dostags.h>
#include <proto/exec.h>
#include <proto/dos.h>

#define ALL (LDF_DEVICES | LDF_VOLUMES | LDF_ASSIGNS)

static struct DosList *make(const char *name, LONG type)
{
    struct DosList *d = MakeDosEntry((STRPTR)name, type);
    if (d == NULL)
        printf("MakeDosEntry(%s) failed\n", name);
    return d;
}

static void add(const char *what, struct DosList *d)
{
    LONG ok, err;
    SetIoErr(77);
    ok = AddDosEntry(d);
    err = IoErr();
    printf("add %s: %s, IoErr %ld\n", what, ok ? "yes" : "no", err);
}

static void rem(const char *what, struct DosList *d)
{
    LONG ok, err;
    LockDosList(ALL | LDF_WRITE);
    SetIoErr(77);
    ok = RemDosEntry(d);
    err = IoErr();
    UnLockDosList(ALL | LDF_WRITE);
    printf("remove %s: %s, IoErr %ld\n", what, ok ? "yes" : "no", err);
}

static void assign(const char *what, const char *name)
{
    BPTR lock = Lock((STRPTR)"", SHARED_LOCK);
    LONG ok, err;
    SetIoErr(77);
    ok = AssignLock((STRPTR)name, lock);
    err = IoErr();
    printf("assign to %s: %s, IoErr %ld\n", what, ok ? "yes" : "no", err);
    if (ok)
        AssignLock((STRPTR)name, 0);
    else
        UnLock(lock);
}

/* The child's side of the locking tests. */
static struct Task *parent;
static ULONG bit;
static ULONG ask;
static LONG got;

static void child(void)
{
    struct DosList *l = AttemptLockDosList(ask);
    got = (ULONG)l > 1;
    if (got)
        UnLockDosList(ask);
    Signal(parent, 1UL << bit);
}

/* Whether another process gets the list with `want` while we have it with `have`. */
static void contend(const char *what, ULONG have, ULONG want)
{
    struct TagItem tags[] = {
        { NP_Entry, (ULONG)child }, { NP_Name, (ULONG)"doslist child" }, { TAG_DONE, 0 } };
    struct DosList *l = have ? LockDosList(have) : NULL;
    ask = want;
    got = -1;
    if (CreateNewProc(tags) != NULL)
        Wait(1UL << bit);
    if (l != NULL)
        UnLockDosList(have);
    printf("%s: %s\n", what, got ? "gets it" : "refused");
}

/* A second process that waits for the list. */
static volatile LONG waited;
static void waiter(void)
{
    LockDosList(ask);
    waited = 1;
    UnLockDosList(ask);
    Signal(parent, 1UL << bit);
}

/* What that process does while we have the list, and once we do not. */
static void wait_for(const char *what, ULONG have, ULONG want, LONG attempt)
{
    struct TagItem tags[] = { { NP_Entry, (ULONG)waiter }, { TAG_DONE, 0 } };
    LONG during;
    have |= LDF_VOLUMES;
    ask = want & LDF_DEVICES ? want : want | LDF_VOLUMES;
    waited = 0;
    if (attempt)
        AttemptLockDosList(have);
    else
        LockDosList(have);
    CreateNewProc(tags);
    Delay(5);
    during = waited;
    UnLockDosList(have);
    Wait(1UL << bit);
    printf("another process's %s: %s, then %s\n", what, during ? "gets it" : "waits",
           waited ? "gets it" : "does not");
}

int main(int argc, char **argv)
{
    struct DosList *dev, *dev2, *vol, *vol2, *vol3, *l, *f;
    BYTE nest;
    UBYTE *n;
    int i, sum = 0;

    parent = FindTask(NULL);
    bit = AllocSignal(-1);

    if (argc > 1 && strcmp(argv[1], "stuck") == 0) {
        LockDosList(LDF_VOLUMES | LDF_READ);
        LockDosList(LDF_VOLUMES | LDF_WRITE);
        return 0;
    }
    if (argc > 1 && strcmp(argv[1], "freelisted") == 0) {
        dev = make("DlTest", DLT_DEVICE);
        AddDosEntry(dev);
        FreeDosEntry(dev);
        return 0;
    }

    dev = make("DlTest", DLT_DEVICE);
    n = (UBYTE *)BADDR(dev->dol_Name);
    for (i = 0; i < (int)sizeof(*dev); i++)
        sum |= i >= 4 && i < 40 && i != 7 ? ((UBYTE *)dev)[i] : 0;
    printf("made: type %ld, name %d \"%s\", next %ld, rest %s\n", dev->dol_Type, n[0], n + 1,
           (LONG)dev->dol_Next, sum ? "set" : "zero");

    add("device", dev);
    dev2 = make("DLTEST", DLT_DEVICE);
    add("device of the same name", dev2);
    vol = make("dltest", DLT_VOLUME);
    vol->dol_misc.dol_volume.dol_VolumeDate.ds_Days = 1;
    add("volume named as the device", vol);
    vol2 = make("DlTest", DLT_VOLUME);
    vol2->dol_misc.dol_volume.dol_VolumeDate.ds_Days = 1;
    add("volume of the same name and date", vol2);
    vol2->dol_misc.dol_volume.dol_VolumeDate.ds_Tick = 1;
    add("volume of the same name, another date", vol2);
    vol3 = make("DlOther", DLT_VOLUME);
    add("another volume", vol3);
    FreeDosEntry(dev2);
    dev2 = make("DlOther", DLT_DEVICE);
    add("device named as a volume", dev2);

    assign("a device's name", "DlTest");
    assign("a volume's name", "DlOther");

    l = LockDosList(ALL | LDF_READ);
    f = FindDosEntry(l, (STRPTR)"dltest", LDF_DEVICES);
    printf("find the device: %s\n", f == dev ? "yes" : "no");
    f = FindDosEntry(l, (STRPTR)"DlTest", LDF_VOLUMES);
    printf("find the volume: %s\n", f == vol ? "the first" : f == vol2 ? "the second" : "no");
    f = FindDosEntry(l, (STRPTR)"DlTest:", LDF_VOLUMES);
    printf("find it with a colon: %s\n", f ? "yes" : "no");
    printf("order:");
    for (f = NextDosEntry(l, ALL); f != NULL; f = NextDosEntry(f, ALL))
        printf("%s", f == dev ? " dev" : f == dev2 ? " dev2" : f == vol ? " vol"
                   : f == vol2 ? " vol2" : f == vol3 ? " vol3" : "");
    printf("\n");
    UnLockDosList(ALL | LDF_READ);

    /* The list is one list, whatever types were locked. */
    l = LockDosList(LDF_VOLUMES | LDF_READ);
    printf("device under a volume lock: %s\n",
           FindDosEntry(l, (STRPTR)"DlTest", LDF_DEVICES) == dev ? "found" : "not found");
    nest = SysBase->TDNestCnt;
    UnLockDosList(LDF_VOLUMES | LDF_READ);
    printf("Forbid while locked: %s\n", nest >= 0 ? "yes" : "no");

    SetIoErr(77);
    l = AttemptLockDosList(LDF_VOLUMES);
    printf("lock without READ or WRITE: %s, IoErr %ld\n", (ULONG)l > 1 ? "yes" : "no", IoErr());
    if ((ULONG)l > 1)
        UnLockDosList(LDF_VOLUMES);
    l = AttemptLockDosList(LDF_READ);
    printf("lock without a type: %s\n", (ULONG)l > 1 ? "yes" : "no");
    if ((ULONG)l > 1)
        UnLockDosList(LDF_READ);
    l = LockDosList(LDF_VOLUMES | LDF_WRITE);
    f = AttemptLockDosList(LDF_VOLUMES | LDF_READ);
    printf("READ inside our WRITE: %s\n", (ULONG)f > 1 ? "yes" : "no");
    if ((ULONG)f > 1)
        UnLockDosList(LDF_VOLUMES | LDF_READ);
    UnLockDosList(LDF_VOLUMES | LDF_WRITE);
    l = LockDosList(LDF_VOLUMES | LDF_READ);
    f = AttemptLockDosList(LDF_VOLUMES | LDF_WRITE);
    printf("WRITE inside our READ: %s\n", (ULONG)f > 1 ? "yes" : "no");
    if ((ULONG)f > 1)
        UnLockDosList(LDF_VOLUMES | LDF_WRITE);
    UnLockDosList(LDF_VOLUMES | LDF_READ);

    l = LockDosList(LDF_VOLUMES | LDF_READ);
    f = AttemptLockDosList(LDF_VOLUMES | LDF_READ);
    printf("READ inside our READ: %s\n", (ULONG)f > 1 ? "yes" : "no");
    if ((ULONG)f > 1)
        UnLockDosList(LDF_VOLUMES | LDF_READ);
    UnLockDosList(LDF_VOLUMES | LDF_READ);
    l = LockDosList(LDF_VOLUMES | LDF_WRITE);
    f = AttemptLockDosList(LDF_VOLUMES | LDF_WRITE);
    printf("WRITE inside our WRITE: %s\n", (ULONG)f > 1 ? "yes" : "no");
    if ((ULONG)f > 1)
        UnLockDosList(LDF_VOLUMES | LDF_WRITE);
    UnLockDosList(LDF_VOLUMES | LDF_WRITE);

    contend("other READ, the list free", 0, LDF_VOLUMES | LDF_READ);
    contend("other WRITE, the list free", 0, LDF_VOLUMES | LDF_WRITE);
    contend("other READ against READ", LDF_VOLUMES | LDF_READ, LDF_VOLUMES | LDF_READ);
    contend("other WRITE against READ", LDF_VOLUMES | LDF_READ, LDF_VOLUMES | LDF_WRITE);
    contend("other READ against WRITE", LDF_VOLUMES | LDF_WRITE, LDF_VOLUMES | LDF_READ);
    contend("other WRITE against WRITE", LDF_VOLUMES | LDF_WRITE, LDF_VOLUMES | LDF_WRITE);
    contend("other devices READ against volumes WRITE", LDF_VOLUMES | LDF_WRITE,
            LDF_DEVICES | LDF_READ);

    wait_for("WRITE against WRITE", LDF_WRITE, LDF_WRITE, 0);
    wait_for("READ against WRITE", LDF_WRITE, LDF_READ, 0);
    wait_for("WRITE against READ", LDF_READ, LDF_WRITE, 0);
    wait_for("READ against READ", LDF_READ, LDF_READ, 0);
    wait_for("devices READ against volumes READ", LDF_READ, LDF_READ | LDF_DEVICES, 0);

    wait_for("READ against an attempted READ", LDF_READ, LDF_READ, 1);

    rem("vol", vol);
    rem("vol again", vol);
    rem("vol2", vol2);
    rem("vol3", vol3);
    rem("dev", dev);
    rem("dev2", dev2);
    l = LockDosList(ALL | LDF_READ);
    printf("left: %s\n", FindDosEntry(l, (STRPTR)"DlTest", ALL)
                             || FindDosEntry(l, (STRPTR)"DlOther", ALL) ? "something" : "nothing");
    UnLockDosList(ALL | LDF_READ);
    FreeDosEntry(vol);
    FreeDosEntry(vol2);
    /* One whose name was freed and cleared. */
    FreeVec(BADDR(vol3->dol_Name));
    vol3->dol_Name = 0;
    FreeDosEntry(vol3);
    FreeDosEntry(dev);
    FreeDosEntry(dev2);
    FreeSignal(bit);
    return 0;
}

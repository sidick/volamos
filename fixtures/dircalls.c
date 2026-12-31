/* dircalls: which packets dos.library sends to a handler for the calls that
 * take more than one: NameFromLock, MatchFirst, ExAll, soft links; and for
 * those on a whole volume (issue #115).
 *
 * As in packetcalls, the program is the handler too. This one has a tree:
 *
 *     HtVol: dir/ a, sub/ deep, up -> /a
 *                 b
 *            file
 *            link -> dir     loop -> loop     away -> HTDEV:dir
 *            flat -> file    host -> SYS:     lost -> none
 *
 * With `notify` it does record locks, StartNotify() and EndNotify() instead
 * (issue #781); a lock at offset 99 always fails.
 *
 * Built with m68k-amigaos-gcc by build_testhandler.sh. The output on a real
 * Kickstart 3.1 is what tests/handler_files_e2e.rs expects. */
#include "packetlog.h"
#include <dos/dosasl.h>
#include <dos/exall.h>
#include <utility/hooks.h>

static const struct Object {
    const char *name;
    LONG parent, type;
    const char *target;
} nodes[] = {
    {"HtVol", 0, ST_ROOT, NULL},     {"dir", 0, ST_USERDIR, NULL},
    {"file", 0, ST_FILE, NULL},      {"link", 0, ST_SOFTLINK, "dir"},
    {"loop", 0, ST_SOFTLINK, "loop"}, {"away", 0, ST_SOFTLINK, "HTDEV:dir"},
    {"flat", 0, ST_SOFTLINK, "file"}, {"host", 0, ST_SOFTLINK, "SYS:"},
    {"lost", 0, ST_SOFTLINK, "none"},
    {"a", 1, ST_FILE, NULL},         {"sub", 1, ST_USERDIR, NULL},
    {"b", 1, ST_FILE, NULL},         {"deep", 10, ST_FILE, NULL},
    {"up", 10, ST_SOFTLINK, "/a"},
};
#define NODES ((LONG)(sizeof(nodes) / sizeof(nodes[0])))

static struct DosList *volume;
static struct FileLock locks[512] __attribute__((aligned(4)));
static LONG lock_node[512];
static LONG lock_count;
static volatile LONG all_known;  /* the handler takes EXAMINE_ALL */
static volatile LONG end_known;  /* and EXAMINE_ALL_END */
static volatile LONG no_parent;  /* PARENT fails */
static volatile LONG no_examine; /* EXAMINE_OBJECT fails */
static volatile LONG no_next;    /* EXAMINE_NEXT fails */
static volatile LONG no_link;    /* READ_LINK fails: 1 with 0, 2 with -1 */
static volatile LONG no_system;  /* IS_FILESYSTEM: 1 says no, 2 is not known,
                                  * 3 the same and nothing can be locked,
                                  * 4 fails */

static struct MsgPort *replies;   /* where NotifyMessages come back to */

/* Sends the client of `request` a message. */
static void notify(struct NotifyRequest *request)
{
    struct NotifyMessage *m = AllocMem(sizeof(*m), MEMF_CLEAR);
    m->nm_ExecMessage.mn_ReplyPort = replies;
    m->nm_ExecMessage.mn_Length = sizeof(*m);
    m->nm_Class = NOTIFY_CLASS;
    m->nm_Code = NOTIFY_CODE;
    m->nm_NReq = request;
    request->nr_MsgCount++;
    PutMsg(request->nr_stuff.nr_Msg.nr_Port, &m->nm_ExecMessage);
}

static LONG new_lock(LONG node, LONG access)
{
    struct FileLock *l = &locks[lock_count];
    lock_node[lock_count++] = node;
    l->fl_Key = lock_count;
    l->fl_Access = access;
    l->fl_Task = port;
    l->fl_Volume = MKBADDR(volume);
    return MKBADDR(l);
}

static LONG node_of(LONG lock)
{
    return lock ? lock_node[((struct FileLock *)BADDR(lock))->fl_Key - 1] : 0;
}

static LONG same_name(const char *a, const char *b, LONG n)
{
    LONG i;
    for (i = 0; i < n; i++)
        if ((a[i] | 32) != (b[i] | 32))
            return 0;
    return a[n] == 0;
}

/* The node `path` leads to from `lock` (0 is the root, and a device or assign in
 * front of the path is not looked at), or minus an error. For a soft link,
 * `*at` and `*end` are where its name is. A link that is the last of the path is
 * only one if `follow` is set. */
static LONG find(LONG lock, const char *path, LONG follow, LONG *at, LONG *end)
{
    const char *colon = strchr(path, ':');
    LONG node = node_of(lock), pos = colon ? colon + 1 - path : 0;
    while (path[pos]) {
        LONG n = 0, i;
        if (path[pos] == '/') {
            if (!node)
                return -ERROR_OBJECT_NOT_FOUND;
            node = nodes[node].parent;
            pos++;
            continue;
        }
        while (path[pos + n] && path[pos + n] != '/')
            n++;
        for (i = 1; i < NODES; i++)
            if (nodes[i].parent == node && same_name(nodes[i].name, path + pos, n))
                break;
        if (i == NODES)
            return -ERROR_OBJECT_NOT_FOUND;
        node = i;
        *at = pos;
        *end = pos + n;
        pos += n;
        if (nodes[node].target && (path[pos] || follow))
            return -ERROR_IS_SOFT_LINK;
        if (path[pos])
            pos++;
    }
    return node;
}

static LONG find_bstr(LONG lock, LONG bstr, LONG follow)
{
    char name[48];
    LONG at, end;
    name_of(name, bstr);
    return find(lock, name, follow, &at, &end);
}

static void fill(LONG bptr, LONG node, LONG key)
{
    struct FileInfoBlock *fib = (struct FileInfoBlock *)BADDR(bptr);
    LONG n = strlen(nodes[node].name);
    fib->fib_DiskKey = key;
    fib->fib_DirEntryType = fib->fib_EntryType = nodes[node].type;
    fib->fib_FileName[0] = n;
    memcpy(fib->fib_FileName + 1, nodes[node].name, n);
    fib->fib_Size = nodes[node].type < 0 ? 1000 + node : 0;
    fib->fib_NumBlocks = node;
    fib->fib_Protection = 5;
    fib->fib_Date.ds_Days = 1000;
    fib->fib_Date.ds_Minute = 20;
    fib->fib_Date.ds_Tick = 30;
    fib->fib_Comment[0] = 4;
    memcpy(fib->fib_Comment + 1, "note", 4);
}

/* EXAMINE_ALL for names only. */
static LONG examine_all(struct DosPacket *p, LONG *error)
{
    struct ExAllControl *control = (struct ExAllControl *)p->dp_Arg5;
    struct ExAllData *last = NULL;
    char *to = (char *)p->dp_Arg2;
    LONG room = p->dp_Arg3, dir = node_of(p->dp_Arg1), i;
    control->eac_Entries = 0;
    for (i = control->eac_LastKey + 1; i < NODES; i++) {
        LONG size = (8 + strlen(nodes[i].name) + 2) & ~1;
        if (nodes[i].parent != dir)
            continue;
        if (control->eac_MatchString &&
            !MatchPatternNoCase(control->eac_MatchString, (STRPTR)nodes[i].name))
            continue;
        if (size > room) {
            *error = 0;
            return DOSTRUE;
        }
        if (last)
            last->ed_Next = (struct ExAllData *)to;
        last = (struct ExAllData *)to;
        last->ed_Next = NULL;
        last->ed_Name = to + 8;
        strcpy(to + 8, nodes[i].name);
        to += size;
        room -= size;
        control->eac_Entries++;
        control->eac_LastKey = i;
    }
    *error = ERROR_NO_MORE_ENTRIES;
    return 0;
}

static void serve(void)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    LONG running = 1;
    port = &me->pr_MsgPort;
    while (running) {
        struct DosPacket *p;
        LONG res1 = DOSTRUE, res2 = 0, node = 0;
        WaitPort((struct MsgPort *)port);
        p = (struct DosPacket *)GetMsg((struct MsgPort *)port)->mn_Node.ln_Name;
        if (p->dp_Type != ACTION_QUIT)
            log_packet(p);
        switch (p->dp_Type) {
        case ACTION_QUIT:
            running = 0;
            break;
        case ACTION_LOCATE_OBJECT:
            node = no_system == 3 ? -ERROR_OBJECT_IN_USE : find_bstr(p->dp_Arg1, p->dp_Arg2, 1);
            if (node >= 0)
                res1 = new_lock(node, p->dp_Arg3);
            break;
        case ACTION_FINDINPUT:
        case ACTION_FINDUPDATE:
        case ACTION_FINDOUTPUT:
            node = find_bstr(p->dp_Arg2, p->dp_Arg3, 1);
            if (node >= 0)
                ((struct FileHandle *)BADDR(p->dp_Arg1))->fh_Arg1 = node;
            break;
        /* Creating what is there already is as good as anything here. */
        case ACTION_CREATE_DIR:
            node = find_bstr(p->dp_Arg1, p->dp_Arg2, 1);
            if (node >= 0)
                res1 = new_lock(node, EXCLUSIVE_LOCK);
            break;
        case ACTION_DELETE_OBJECT:
            node = find_bstr(p->dp_Arg1, p->dp_Arg2, 0);
            break;
        case ACTION_MAKE_LINK:
            node = find_bstr(p->dp_Arg1, p->dp_Arg2, 0);
            break;
        case ACTION_RENAME_OBJECT:
            node = find_bstr(p->dp_Arg1, p->dp_Arg2, 0);
            if (node >= 0)
                node = find_bstr(p->dp_Arg3, p->dp_Arg4, 0);
            break;
        case ACTION_SET_PROTECT:
        case ACTION_SET_COMMENT:
        case ACTION_SET_DATE:
        case ACTION_SET_OWNER:
            node = find_bstr(p->dp_Arg2, p->dp_Arg3, 1);
            break;
        case ACTION_READ_LINK: {
            const char *path = (const char *)p->dp_Arg2;
            char *to = (char *)p->dp_Arg3;
            LONG at = 0, end = 0;
            if (no_link) {
                res1 = no_link == 1 ? 0 : -1;
                res2 = ERROR_OBJECT_IN_USE;
                break;
            }
            node = find(p->dp_Arg1, path, 1, &at, &end);
            if (node != -ERROR_IS_SOFT_LINK) {
                res1 = -1;
                res2 = ERROR_OBJECT_NOT_FOUND;
            } else {
                char link[100], name[48];
                LONG i, found;
                memcpy(name, path, end);
                name[end] = 0;
                found = find(p->dp_Arg1, name, 0, &i, &i);
                link[0] = 0;
                if (!strchr(nodes[found].target, ':')) {
                    memcpy(link, path, at);
                    link[at] = 0;
                }
                strcat(link, nodes[found].target);
                strcat(link, path + end);
                if ((LONG)strlen(link) >= p->dp_Arg4) {
                    res1 = -2;
                    res2 = ERROR_LINE_TOO_LONG;
                } else {
                    strcpy(to, link);
                    res1 = strlen(link);
                }
            }
            node = 0;
            break;
        }
        case ACTION_COPY_DIR:
            res1 = new_lock(node_of(p->dp_Arg1), SHARED_LOCK);
            break;
        case ACTION_COPY_DIR_FH:
            res1 = new_lock(p->dp_Arg1, SHARED_LOCK);
            break;
        case ACTION_PARENT_FH:
            res1 = new_lock(nodes[p->dp_Arg1].parent, SHARED_LOCK);
            break;
        case ACTION_PARENT:
            node = node_of(p->dp_Arg1);
            if (no_parent)
                node = -ERROR_OBJECT_IN_USE;
            else if (node)
                res1 = new_lock(nodes[node].parent, SHARED_LOCK);
            else
                res1 = 0;
            break;
        case ACTION_SAME_LOCK:
            res1 = node_of(p->dp_Arg1) == node_of(p->dp_Arg2) ? DOSTRUE : DOSFALSE;
            break;
        case ACTION_EXAMINE_OBJECT:
            if (no_examine)
                node = -ERROR_OBJECT_IN_USE;
            else
                fill(p->dp_Arg2, node_of(p->dp_Arg1), 0);
            break;
        case ACTION_EXAMINE_FH:
            fill(p->dp_Arg2, p->dp_Arg1, 0);
            break;
        case ACTION_EXAMINE_NEXT: {
            LONG dir = node_of(p->dp_Arg1);
            node = ((struct FileInfoBlock *)BADDR(p->dp_Arg2))->fib_DiskKey + 1;
            while (node < NODES && nodes[node].parent != dir)
                node++;
            if (no_next)
                node = -ERROR_OBJECT_IN_USE;
            else if (node == NODES)
                node = -ERROR_NO_MORE_ENTRIES;
            else
                fill(p->dp_Arg2, node, node);
            break;
        }
        case ACTION_EXAMINE_ALL:
            if (all_known)
                res1 = examine_all(p, &res2);
            else
                node = -ERROR_ACTION_NOT_KNOWN;
            break;
        case ACTION_EXAMINE_ALL_END:
            if (!end_known)
                node = -ERROR_ACTION_NOT_KNOWN;
            break;
        case ACTION_INFO: {
            struct InfoData *info = (struct InfoData *)BADDR(p->dp_Arg2);
            info->id_NumBlocks = 1234;
            info->id_VolumeNode = MKBADDR(volume);
            break;
        }
        case ACTION_MORE_CACHE:
            res1 = p->dp_Arg1 == 99 ? 0 : 42;
            res2 = p->dp_Arg1 == 99 ? ERROR_NO_FREE_STORE : 43;
            break;
        case ACTION_INHIBIT:
            res2 = 44;
            break;
        case ACTION_RENAME_DISK:
        case ACTION_FORMAT: {
            char name[48];
            name_of(name, p->dp_Arg1);
            if (!strcmp(name, "bad"))
                node = -ERROR_OBJECT_IN_USE;
            break;
        }
        case ACTION_LOCK_RECORD:
            if (p->dp_Arg2 == 99)
                node = p->dp_Arg4 & 1 ? -ERROR_LOCK_COLLISION : -ERROR_LOCK_TIMEOUT;
            break;
        case ACTION_FREE_RECORD:
            if (p->dp_Arg2 == 99)
                node = -ERROR_RECORD_NOT_LOCKED;
            break;
        case ACTION_ADD_NOTIFY: {
            struct NotifyRequest *request = (struct NotifyRequest *)p->dp_Arg1;
            LONG at, end;
            node = find(0, (const char *)request->nr_FullName, 1, &at, &end);
            if (node >= 0 && request->nr_Flags & NRF_NOTIFY_INITIAL) {
                notify(request);
                notify(request);
            }
            break;
        }
        case ACTION_REMOVE_NOTIFY:
            if (((struct NotifyRequest *)p->dp_Arg1)->nr_UserData == 99)
                node = -ERROR_OBJECT_IN_USE;
            break;
        case ACTION_FREE_LOCK:
        case ACTION_END:
            break;
        case ACTION_IS_FILESYSTEM:
            if (no_system)
                res1 = 0;
            if (no_system >= 2)
                res2 = no_system == 4 ? ERROR_OBJECT_IN_USE : ERROR_ACTION_NOT_KNOWN;
            break;
        default:
            node = -ERROR_ACTION_NOT_KNOWN;
        }
        if (node < 0) {
            res1 = 0;
            res2 = -node;
        }
        if (!running)
            Forbid();
        ReplyPkt(p, res1, res2);
    }
}

static struct Hook hook;
static LONG use_hook, asked, asked_type;

static struct {
    struct AnchorPath ap;
    char more[80];
} anchor __attribute__((aligned(4)));

static void show_anchor(const char *call, LONG error)
{
    struct AnchorPath *ap = &anchor.ap;
    LONG err = IoErr();
    static char line[40];
    sprintf(line, "%s", call);
    show(line, error, err, 0);
    if (error == 0 || error == ERROR_BUFFER_OVERFLOW) {
        printf("    '%s' in '%s' type %ld size %ld flags %ld", ap->ap_Info.fib_FileName,
               ap->ap_Strlen ? (char *)ap->ap_Buf : "-", ap->ap_Info.fib_DirEntryType,
               ap->ap_Info.fib_Size, (LONG)(UBYTE)ap->ap_Flags);
        if (ap->ap_Last && ap->ap_Last->an_Lock && no_system != 1 && no_system < 3)
            printf(" lock%ld", ((struct FileLock *)BADDR(ap->ap_Last->an_Lock))->fl_Key);
        printf("\n");
    } else
        printf("    flags %ld%s\n", (LONG)(UBYTE)ap->ap_Flags, ap->ap_Base ? " chain" : "");
}

/* One scan: `flags` before MatchFirst, into directories if `deep`, and given up
 * after `most` calls. */
static void scan(const char *pattern, LONG flags, LONG deep, LONG most, LONG room)
{
    struct AnchorPath *ap = &anchor.ap;
    LONG error;
    memset(&anchor, 0, sizeof(anchor));
    ap->ap_Strlen = room;
    ap->ap_Flags = flags;
    printf("scan '%s'%s%s\n", pattern, flags ? ", entered" : "", deep ? ", deep" : "");
    SetIoErr(77);
    error = MatchFirst((STRPTR)pattern, ap);
    show_anchor("MatchFirst", error);
    while (error == 0 && --most) {
        if (ap->ap_Flags & APF_DIDDIR)
            ap->ap_Flags &= ~APF_DIDDIR;
        else if (deep && ap->ap_Info.fib_DirEntryType > 0 &&
                 ap->ap_Info.fib_DirEntryType != ST_SOFTLINK)
            ap->ap_Flags |= APF_DODIR;
        SetIoErr(77);
        error = MatchNext(ap);
        show_anchor("MatchNext", error);
    }
    SetIoErr(77);
    MatchEnd(ap);
    show("MatchEnd", 0, IoErr(), 0);
}

/* An eac_MatchFunc that turns down any name with an "s" in it. */
static ULONG accept(struct Hook *h __asm("a0"), struct ExAllData *ed __asm("a1"),
                    LONG *type __asm("a2"))
{
    asked++;
    asked_type = *type;
    return strchr(ed->ed_Name, 's') == NULL;
}

/* All of a directory by ExAll(), in a buffer of `size`. */
static void all(BPTR lock, LONG size, LONG type, STRPTR match, LONG stop)
{
    static LONG data[128];
    struct ExAllControl *control = AllocDosObject(DOS_EXALLCONTROL, NULL);
    LONG more, err;
    printf("ExAll size %ld type %ld%s, handler: %s\n", size, type, match ? " matching" : "",
           all_known ? "yes" : "no");
    control->eac_LastKey = 0;
    control->eac_MatchString = match;
    control->eac_MatchFunc = use_hook ? &hook : NULL;
    do {
        struct ExAllData *ed = (struct ExAllData *)data;
        LONG i;
        SetIoErr(77);
        more = ExAll(lock, ed, size, type, control);
        err = IoErr();
        show("ExAll", more, err, 0);
        printf("    entries %ld%s", control->eac_Entries, control->eac_LastKey ? ", key" : "");
        if (use_hook)
            printf(", hook asked %ld, type %ld", asked, asked_type);
        printf("\n");
        asked = asked_type = 0;
        for (i = 0; i < (LONG)control->eac_Entries && ed; i++, ed = ed->ed_Next) {
            printf("    '%s' at %ld, name at %ld", ed->ed_Name, (LONG)ed - (LONG)data,
                   (LONG)ed->ed_Name - (LONG)data);
            if (type >= ED_TYPE)
                printf(" type %ld", ed->ed_Type);
            if (type >= ED_SIZE)
                printf(" size %ld", ed->ed_Size);
            if (type >= ED_PROTECTION)
                printf(" prot %ld", ed->ed_Prot);
            if (type >= ED_DATE)
                printf(" date %ld %ld %ld", ed->ed_Days, ed->ed_Mins, ed->ed_Ticks);
            if (type >= ED_COMMENT)
                printf(" '%s'", ed->ed_Comment);
            printf("\n");
        }
    } while (more && --stop);
    if (more) {
        SetIoErr(77);
        ExAllEnd(lock, (struct ExAllData *)data, size, type, control);
        show("ExAllEnd", 0, IoErr(), 0);
    }
    FreeDosObject(DOS_EXALLCONTROL, control);
}

/* For volamos alone, given an argument: what a real Kickstart makes of a
 * READ_LINK that fails is of no use (IoErr() is 264, or the link leads to an
 * empty name, wherever that is), and after an EXAMINE_OBJECT that fails
 * NameFromLock() leaves a lock behind. */
static void failures(LONG deep)
{
    static struct NotifyRequest request;
    char *own = AllocMem(64, 0), *other;
    static struct AnchorPath again __attribute__((aligned(4)));
    static char buf[100];
    LONG result, error;
    no_examine = 1;
    DO(NameFromLock(deep, buf, 100), 0);
    no_examine = 0;
    for (no_link = 1; no_link <= 2; no_link++) {
        DO(Lock("HTDEV:link", SHARED_LOCK), 'l');
        DO(Open("HTDEV:link/a", MODE_OLDFILE), 'p');
        scan("HTDEV:link/#?", 0, 0, 9, 80);
        scan("HTDEV:l#?/a", 0, 0, 9, 80);
    }
    no_link = 0;
    /* An AnchorPath used for a second scan without MatchEnd(). */
    memset(&again, 0, sizeof(again));
    DO(MatchFirst("SYS:#?", &again), 0);
    DO(MatchFirst("HTDEV:file", &again), 0);
    DO(MatchNext(&again), 0);
    DO(MatchNext(&again), 0);
    /* nr_Name is another one by the time of EndNotify(). */
    strcpy(own, "HTDEV:file");
    request.nr_Name = own;
    request.nr_Flags = NRF_SEND_SIGNAL;
    request.nr_stuff.nr_Signal.nr_Task = FindTask(NULL);
    request.nr_stuff.nr_Signal.nr_SignalNum = SIGBREAKB_CTRL_F;
    StartNotify(&request);
    request.nr_Name = "HTDEV:dir";
    EndNotify(&request);
    count = 0;
    other = AllocMem(64, 0);
    printf("the program's own name: %s\n", other == own ? "freed" : "left alone");
    FreeMem(other, 64);
    FreeMem(own, 64);
}

/* What the device list has for the assign `name`. */
static void entry(const char *name)
{
    struct DosList *list = LockDosList(LDF_ASSIGNS | LDF_READ);
    struct DosList *at = FindDosEntry(list, (STRPTR)name, LDF_ASSIGNS);
    if (!at) {
        printf("    no entry\n");
    } else {
        struct AssignList *more;
        LONG path = at->dol_Type == DLT_LATE || at->dol_Type == DLT_NONBINDING;
        printf("    type %ld, port %s,", at->dol_Type,
               !at->dol_Task ? "none" : at->dol_Task == port ? "the handler's" : "another");
        if (at->dol_Lock && at->dol_Task == port)
            printf(" lock%ld", ((struct FileLock *)BADDR(at->dol_Lock))->fl_Key);
        else
            printf(at->dol_Lock ? " a lock" : " no lock");
        if (path)
            printf(", path '%s'", at->dol_misc.dol_assign.dol_AssignName);
        for (more = at->dol_misc.dol_assign.dol_List; more; more = more->al_Next) {
            struct FileLock *l = (struct FileLock *)BADDR(more->al_Lock);
            if (l->fl_Task == port)
                printf(" + lock%ld", l->fl_Key);
            else
                printf(" + a lock");
        }
        printf("\n");
    }
    UnLockDosList(LDF_ASSIGNS | LDF_READ);
}

/* What GetDeviceProc() gives for `name`, one time after the other. */
static void procs(const char *name)
{
    struct DevProc *proc = NULL;
    LONG i, n;
    printf("GetDeviceProc(\"%s\")\n", name);
    for (n = 0; n < 5; n++) {
        SetIoErr(77);
        proc = GetDeviceProc((STRPTR)name, proc);
        if (!proc)
            break;
        printf("    port %s, ", proc->dvp_Port == port ? "the handler's" : "another");
        if (proc->dvp_Port == port && proc->dvp_Lock)
            printf("lock%ld, ", ((struct FileLock *)BADDR(proc->dvp_Lock))->fl_Key);
        else
            printf(proc->dvp_Lock ? "a lock, " : "no lock, ");
        printf("flags %ld, entry %s\n", proc->dvp_Flags, proc->dvp_DevNode ? "yes" : "no");
        for (i = 0; i < count; i++)
            printf("  %s\n", entries[i].text);
        count = 0;
    }
    show("    then", (LONG)proc, IoErr(), 0);
    if (proc) {
        FreeDeviceProc(proc);
        show("    FreeDeviceProc", 0, 0, 0);
    }
}

/* What DeviceProc() gives for `name`: the lock is its IoErr(). */
static void old_proc(const char *name)
{
    struct MsgPort *found = (struct MsgPort *)DeviceProc((STRPTR)name);
    LONG lock = IoErr();
    printf("DeviceProc(\"%s\")\n", name);
    if (found == port && lock)
        printf("    the handler's, lock%ld\n", ((struct FileLock *)BADDR(lock))->fl_Key);
    else
        printf("    %s, %ld\n", found ? "another" : "none", found ? 0 : lock);
    for (lock = 0; lock < count; lock++)
        printf("  %s\n", entries[lock].text);
    count = 0;
}

/* Takes an assign off the list. */
static struct DosList *taken(const char *name)
{
    struct DosList *list = LockDosList(LDF_ASSIGNS | LDF_WRITE);
    struct DosList *at = FindDosEntry(list, (STRPTR)name, LDF_ASSIGNS);
    if (at)
        RemDosEntry(at);
    UnLockDosList(LDF_ASSIGNS | LDF_WRITE);
    return at;
}

/* Assigns to several directories, and to a path (issue #778). */
static void assigns(LONG dir, LONG sub)
{
    LONG result, error, fh, lock;
    static char buf[100];

    DO(AssignLock("HtMany", Lock("HTDEV:dir", SHARED_LOCK)), 0);
    entry("HtMany");
    procs("HTMANY:x");
    DO(AssignAdd("HtMany", Lock("HTDEV:dir/sub", SHARED_LOCK)), 0);
    entry("HtMany");
    procs("HTMANY:x");
    DO(Lock("HTMANY:a", SHARED_LOCK), 'l');
    DO(Lock("HTMANY:deep", SHARED_LOCK), 'l');
    DO(Lock("HTMANY:none", SHARED_LOCK), 'l');
    DO(Lock("HTMANY:up", SHARED_LOCK), 'l');
    fh = DO(Open("HTMANY:deep", MODE_OLDFILE), 'p');
    DO(Close(fh), 0);
    DO(Open("HTMANY:none", MODE_OLDFILE), 'p');
    DO(Open("HTMANY:deep", MODE_NEWFILE), 'p');
    DO(Open("HTMANY:deep", MODE_READWRITE), 'p');
    DO(CreateDir("HTMANY:deep"), 'l');
    DO(DeleteFile("HTMANY:deep"), 0);
    DO(DeleteFile("HTMANY:none"), 0);
    DO(SetProtection("HTMANY:deep", 5), 0);
    DO(MakeLink("HTMANY:deep", (LONG)"text", LINK_SOFT), 0);
    DO(Rename("HTMANY:deep", "HTDEV:file"), 0);
    DO(Rename("HTMANY:a", "HTMANY:deep"), 0);
    DO(Rename("HTDEV:file", "HTMANY:deep"), 0);
    DO(Rename("HTMANY:none", "HTDEV:file"), 0);
    scan("HTMANY:deep", 0, 0, 9, 80);
    scan("HTMANY:#?", 0, 0, 9, 80);
    DO(IsFileSystem("HTMANY:"), 0);
    lock = DO(Lock("HTMANY:deep", SHARED_LOCK), 'l');
    DO(NameFromLock(lock, buf, 100), 0);
    printf("    '%s'\n", buf);

    DO(RemAssignList("HtMany", sub), 0);
    entry("HtMany");
    DO(Lock("HTMANY:deep", SHARED_LOCK), 'l');
    DO(RemAssignList("HtMany", sub), 0);
    DO(AssignAdd("HtMany", Lock("HTDEV:dir/sub", SHARED_LOCK)), 0);
    DO(AssignAdd("HtMany", Lock("HTDEV:", SHARED_LOCK)), 0);
    entry("HtMany");
    DO(RemAssignList("HtMany", dir), 0);
    entry("HtMany");
    DO(Lock("HTMANY:file", SHARED_LOCK), 'l');
    DO(AssignLock("HtMany", 0), 0);
    entry("HtMany");
    /* The only directory. */
    DO(AssignLock("HtMany", Lock("HTDEV:dir", SHARED_LOCK)), 0);
    DO(RemAssignList("HtMany", dir), 0);
    entry("HtMany");
    /* The same directory twice. */
    DO(AssignLock("HtMany", Lock("HTDEV:dir", SHARED_LOCK)), 0);
    DO(AssignAdd("HtMany", Lock("HTDEV:dir", SHARED_LOCK)), 0);
    DO(RemAssignList("HtMany", dir), 0);
    entry("HtMany");
    DO(AssignLock("HtMany", 0), 0);

    /* What is no assign. */
    DO(AssignAdd("HtNone", 0), 0);
    DO(AssignAdd("HtVol", dir), 0);
    DO(AssignAdd("HtDev", dir), 0);
    DO(RemAssignList("HtNone", dir), 0);
    DO(RemAssignList("HtVol", dir), 0);
    DO(AssignPath("HtVol", "HTDEV:dir"), 0);
    DO(AssignLate("HtDev", "HTDEV:dir"), 0);
    DO(AssignPath("ANameThatHasMoreThanThirtyCharacters", "HTDEV:dir"), 0);
    DO(AssignAdd("ANameThatHasMoreThanThirtyCharacters", 0), 0);
    DO(AssignPath("HtMany", ""), 0);
    entry("HtMany");
    DO(AssignLock("HtMany", 0), 0);

    /* The first directory on another volume than the second. */
    DO(AssignLock("HtMany", Lock("SYS:", SHARED_LOCK)), 0);
    DO(AssignAdd("HtMany", Lock("HTDEV:dir", SHARED_LOCK)), 0);
    entry("HtMany");
    DO(Lock("HTMANY:sub", SHARED_LOCK), 'l');
    DO(Lock("HTMANY:none", SHARED_LOCK), 'p');
    fh = DO(Open("HTMANY:a", MODE_OLDFILE), 'p');
    DO(Close(fh), 0);
    fh = DO(Open("HTMANY:dircalls", MODE_OLDFILE), 'p');
    DO(Close(fh), 0);
    DO(Open("HTMANY:none/x", MODE_NEWFILE), 'p');
    DO(Open("HTMANY:none/x", MODE_READWRITE), 'p');
    DO(CreateDir("HTMANY:sub/deep"), 'l');
    DO(RemAssignList("HtMany", dir), 0);
    entry("HtMany");
    DO(AssignLock("HtMany", 0), 0);
    DO(AssignLock("HtMany", Lock("HTDEV:dir", SHARED_LOCK)), 0);
    DO(AssignAdd("HtMany", Lock("SYS:", SHARED_LOCK)), 0);
    fh = DO(Open("HTMANY:dircalls", MODE_OLDFILE), 'p');
    DO(Close(fh), 0);
    DO(AssignLock("HtMany", 0), 0);

    /* A path, looked up each time or the first time. */
    DO(AssignPath("HtMany", "HTDEV:dir"), 0);
    entry("HtMany");
    DO(Lock("HTMANY:a", SHARED_LOCK), 'l');
    DO(Lock("HTMANY:none", SHARED_LOCK), 'l');
    fh = DO(Open("HTMANY:a", MODE_OLDFILE), 'p');
    DO(Close(fh), 0);
    DO(DeleteFile("HTMANY:a"), 0);
    DO(Rename("HTMANY:a", "HTMANY:b"), 0);
    procs("HTMANY:a");
    scan("HTMANY:a", 0, 0, 9, 80);
    entry("HtMany");
    DO(AssignAdd("HtMany", sub), 0);
    DO(RemAssignList("HtMany", dir), 0);
    DO(AssignPath("HtMany", "HTDEV:none"), 0);
    DO(Lock("HTMANY:a", SHARED_LOCK), 'l');
    DO(AssignPath("HtMany", "HTNONE:x"), 0);
    DO(Lock("HTMANY:a", SHARED_LOCK), 'l');
    DO(AssignLate("HtMany", "HTDEV:none"), 0);
    entry("HtMany");
    DO(Lock("HTMANY:a", SHARED_LOCK), 'l');
    entry("HtMany");
    DO(AssignLate("HtMany", "HTDEV:dir"), 0);
    DO(AssignAdd("HtMany", sub), 0);
    DO(RemAssignList("HtMany", dir), 0);
    entry("HtMany");
    procs("HTMANY:x");
    entry("HtMany");
    DO(Lock("HTMANY:a", SHARED_LOCK), 'l');
    DO(AssignAdd("HtMany", Lock("HTDEV:dir/sub", SHARED_LOCK)), 0);
    DO(Lock("HTMANY:deep", SHARED_LOCK), 'l');
    DO(AssignPath("HtMany", "HTDEV:dir/sub"), 0);
    entry("HtMany");
    /* An assign to a path on an assign. */
    DO(AssignPath("HtOther", "HTMANY:"), 0);
    DO(Lock("HTOTHER:deep", SHARED_LOCK), 'l');
    DO(AssignLock("HtOther", 0), 0);
    DO(AssignLock("HtMany", 0), 0);

    /* A scan's directory in the second one, then also after one elsewhere. */
    DO(AssignLock("HtMany", Lock("HTDEV:dir/sub", SHARED_LOCK)), 0);
    DO(AssignAdd("HtMany", Lock("HTDEV:dir", SHARED_LOCK)), 0);
    scan("HTMANY:sub/deep", 0, 0, 9, 80);
    scan("HTMANY:sub/#?", 0, 0, 9, 80);
    DO(AssignLock("HtMany", Lock("SYS:", SHARED_LOCK)), 0);
    DO(AssignAdd("HtMany", Lock("HTDEV:dir", SHARED_LOCK)), 0);
    scan("HTMANY:sub/deep", 0, 0, 9, 80);

    /* Taken off the list by hand, and put back. */
    lock = DO((LONG)taken("HtMany"), 'p');
    DO(Lock("HTMANY:a", SHARED_LOCK), 'l');
    DO(Lock("HTMANY:dircalls", SHARED_LOCK), 'p');
    entry("HtMany");
    DO(AddDosEntry((struct DosList *)lock), 0);
    DO(Lock("HTMANY:a", SHARED_LOCK), 'l');
    fh = DO(Open("HTMANY:dircalls", MODE_OLDFILE), 'p');
    DO(Close(fh), 0);
    entry("HtMany");

    /* A path on an assign that comes to lead elsewhere. */
    DO(AssignLock("HtMany", Lock("SYS:", SHARED_LOCK)), 0);
    DO(AssignPath("HtOther", "HTMANY:"), 0);
    DO(AssignLock("HtMany", Lock("HTDEV:dir", SHARED_LOCK)), 0);
    DO(Lock("HTOTHER:a", SHARED_LOCK), 'l');

    /* The call from before GetDeviceProc(). */
    old_proc("HTMANY:a");
    old_proc("HTOTHER:a");
    DO(AssignLate("HtOther", "HTDEV:dir"), 0);
    old_proc("HTOTHER:a");
    entry("HtOther");
    DO(AssignLock("HtOther", 0), 0);
    DO(AssignLock("HtMany", 0), 0);
}

static LONG messages(struct MsgPort *at)
{
    struct Message *m;
    LONG n = 0;
    while ((m = GetMsg(at)) != NULL)
        n++;
    return n;
}

/* StartNotify and EndNotify of one name. */
static void watch(const char *name, ULONG data)
{
    static struct NotifyRequest request;
    LONG result, error;
    memset(&request, 0, sizeof(request));
    request.nr_Name = (STRPTR)name;
    request.nr_UserData = data;
    request.nr_Flags = NRF_SEND_SIGNAL;
    request.nr_stuff.nr_Signal.nr_Task = FindTask(NULL);
    request.nr_stuff.nr_Signal.nr_SignalNum = SIGBREAKB_CTRL_F;
    printf("notify '%s'\n", name);
    DO(StartNotify(&request), 0);
    printf("    '%s', handler %s, %ld messages\n",
           request.nr_FullName ? (char *)request.nr_FullName : "-",
           request.nr_Handler == port ? "ours" : request.nr_Handler ? "another" : "none",
           request.nr_MsgCount);
    if (result) {
        DO((EndNotify(&request), 0), 0);
        printf("    name %s, handler %s\n", request.nr_FullName ? "set" : "none",
               request.nr_Handler ? "set" : "none");
    }
}

static void records(void)
{
    LONG result, error;
    BPTR f = Open("HTDEV:file", MODE_OLDFILE), g = Open("HTDEV:dir/a", MODE_OLDFILE);
    BPTR nil = Open("NIL:", MODE_OLDFILE);
    struct RecordLock two[] = {{f, 1, 2, REC_EXCLUSIVE}, {g, 3, 4, REC_SHARED_IMMED}, {0}};
    struct RecordLock bad[] = {{f, 1, 2, REC_EXCLUSIVE}, {g, 3, 4, REC_SHARED},
                               {f, 99, 4, REC_SHARED}, {f, 5, 6, REC_SHARED}, {0}};
    struct RecordLock now[] = {{g, 3, 4, REC_SHARED}, {f, 99, 4, REC_SHARED_IMMED}, {0}};
    struct RecordLock mixed[] = {{f, 1, 2, REC_EXCLUSIVE}, {nil, 3, 4, REC_SHARED_IMMED}, {0}};

    count = 0;
    DO(LockRecord(f, 10, 20, REC_EXCLUSIVE, 50), 0);
    DO(LockRecord(f, 10, 20, REC_SHARED_IMMED, 0), 0);
    DO(LockRecord(f, 99, 20, REC_EXCLUSIVE, 50), 0);
    DO(LockRecord(f, 99, 20, REC_EXCLUSIVE_IMMED, 50), 0);
    DO(LockRecord(f, 10, 20, 7, 50), 0);
    DO(UnLockRecord(f, 10, 20), 0);
    DO(UnLockRecord(f, 99, 20), 0);
    DO(LockRecords(two, 50), 0);
    DO(UnLockRecords(two), 0);
    DO(LockRecords(bad, 50), 0);
    DO(UnLockRecords(bad), 0);
    DO(LockRecords(now, 50), 0);
    DO(LockRecords(two + 2, 50), 0);
    DO(UnLockRecords(two + 2), 0);
    DO(LockRecord(nil, 10, 20, REC_EXCLUSIVE, 50), 0);
    DO(UnLockRecord(nil, 10, 20), 0);
    DO(LockRecords(mixed, 50), 0);
    DO(UnLockRecords(mixed), 0);
    DO(Close(f), 0);
    DO(Close(g), 0);
    Close(nil);
}

static void notifications(LONG root, LONG dir)
{
    static struct NotifyRequest a, b;
    struct MsgPort *client = CreateMsgPort();
    BPTR old;
    LONG result, error;

    replies = CreateMsgPort();
    watch("HTDEV:file", 0);
    watch("HTVOL:dir/a", 0);
    watch("htdev:DIR/A", 0);
    watch("HTDEV:", 0);
    watch("HTDEV:dir/", 0);
    watch("HTDEV:none", 0);
    watch("HTDEV:none/none", 0);
    watch("HTDEV:file", 99);
    watch("HTDEV:link", 0);
    watch("HTDEV:link/a", 0);
    watch("HTDEV:loop", 0);
    watch("NOWHERE:x", 0);
    watch("NIL:", 0);
    old = CurrentDir(dir);
    watch("a", 0);
    watch("sub/deep", 0);
    watch("", 0);
    watch("/file", 0);
    watch(":file", 0);
    watch("none", 0);
    no_parent = 1;
    watch("a", 0);
    no_parent = 0;
    CurrentDir(root);
    watch("file", 0);
    watch("", 0);
    CurrentDir(old);
    AssignLock("HtMany", Lock("HTDEV:", SHARED_LOCK));
    count = 0;
    watch("HTMANY:file", 0);
    AssignLock("HtMany", Lock("HTDEV:dir", SHARED_LOCK));
    count = 0;
    watch("HTMANY:a", 0);
    watch("HTMANY:", 0);
    AssignAdd("HtMany", Lock("HTDEV:dir/sub", SHARED_LOCK));
    count = 0;
    watch("HTMANY:a", 0);
    watch("HTMANY:deep", 0);
    watch("HTMANY:none", 0);
    AssignPath("HtMany", "HTDEV:dir");
    count = 0;
    watch("HTMANY:a", 0);
    AssignLock("HtMany", 0);
    count = 0;

    /* A request that is used again, and fails before there is a packet. */
    a.nr_Name = "HTDEV:file";
    a.nr_Flags = NRF_SEND_SIGNAL;
    a.nr_stuff.nr_Signal.nr_Task = FindTask(NULL);
    a.nr_stuff.nr_Signal.nr_SignalNum = SIGBREAKB_CTRL_F;
    StartNotify(&a);
    EndNotify(&a);
    count = 0;
    a.nr_Name = "a";
    old = CurrentDir(dir);
    no_parent = 1;
    DO(StartNotify(&a), 0);
    no_parent = 0;
    CurrentDir(old);
    printf("    '%s'\n", a.nr_FullName ? (char *)a.nr_FullName : "-");
    memset(&a, 0, sizeof(a));

    /* Messages that are still there. */
    a.nr_Name = b.nr_Name = "HTDEV:file";
    a.nr_Flags = b.nr_Flags = NRF_SEND_MESSAGE | NRF_NOTIFY_INITIAL;
    a.nr_stuff.nr_Msg.nr_Port = b.nr_stuff.nr_Msg.nr_Port = client;
    DO(StartNotify(&a), 0);
    DO(StartNotify(&b), 0);
    printf("counts %ld and %ld\n", a.nr_MsgCount, b.nr_MsgCount);
    DO((EndNotify(&a), 0), 0);
    printf("counts %ld and %ld\n", a.nr_MsgCount, b.nr_MsgCount);
    printf("%ld replied, ", messages(replies));
    printf("%ld left\n", messages(client));
    DO((EndNotify(&b), 0), 0);
    printf("%ld replied\n", messages(replies));
}

int main(int argc, char **argv)
{
    struct Process *me = (struct Process *)FindTask(NULL);
    struct DosList *dev = MakeDosEntry("HtDev", DLT_DEVICE);
    static struct DateStamp when = {1, 2, 3};
    static struct InfoData info __attribute__((aligned(4)));
    static char buf[100], match[40];
    BPTR root, dir, sub, deep, old, fh;
    LONG result, error;

    me->pr_WindowPtr = (APTR)-1;
    volume = MakeDosEntry("HtVol", DLT_VOLUME);
    CreateNewProcTags(NP_Entry, (ULONG)serve, NP_StackSize, 8000, NP_Priority, 5, NP_Name,
                      (ULONG)"dircalls handler", TAG_DONE);
    while (!port)
        Delay(1);
    dev->dol_Task = volume->dol_Task = (struct MsgPort *)port;
    AddDosEntry(dev);
    AddDosEntry(volume);

    root = DO(Lock("HTDEV:", SHARED_LOCK), 'l');
    dir = DO(Lock("HTDEV:dir", SHARED_LOCK), 'l');
    sub = DO(Lock("HTDEV:dir/sub", SHARED_LOCK), 'l');
    deep = DO(Lock("HTDEV:dir/sub/deep", SHARED_LOCK), 'l');

    if (argc > 1) {
        if (!strcmp(argv[1], "assigns"))
            assigns(dir, sub);
        else if (!strcmp(argv[1], "notify")) {
            records();
            notifications(root, dir);
        } else
            failures(deep);
        goto end;
    }

    /* Names. */
#define NAME(call)                 \
    do {                           \
        strcpy(buf, "?????????");  \
        SetIoErr(77);              \
        result = call;             \
        show(#call, result, IoErr(), 0); \
        printf("    '%s'\n", buf); \
    } while (0)
    NAME(NameFromLock(root, buf, 100));
    NAME(NameFromLock(dir, buf, 100));
    NAME(NameFromLock(deep, buf, 100));
    NAME(NameFromLock(deep, buf, 19));
    NAME(NameFromLock(deep, buf, 18));
    NAME(NameFromLock(deep, buf, 7));
    NAME(NameFromLock(root, buf, 7));
    NAME(NameFromLock(root, buf, 6));
    no_parent = 1;
    NAME(NameFromLock(deep, buf, 100));
    no_parent = 0;
    fh = DO(Open("HTDEV:dir/a", MODE_OLDFILE), 'p');
    NAME(NameFromFH(fh, buf, 100));
    NAME(NameFromFH(fh, buf, 11));
    DO(Close(fh), 0);

    for (error = 1; error < 20; error++) {
        strcpy(buf, "?????????");
        SetIoErr(77);
        result = NameFromLock(deep, buf, error);
        printf("%ld: %ld, IoErr %ld, %ld packets, '%s'\n", error, result, IoErr(), count, buf);
        count = 0;
    }
    fflush(stdout);

    /* Scans. */
    scan("HTDEV:file", 0, 0, 9, 80);
    scan("HTDEV:dir/a", 0, 0, 9, 80);
    scan("HTDEV:none", 0, 0, 9, 80);
    scan("HTDEV:none/a", 0, 0, 9, 80);
    scan("HTDEV:none/#?", 0, 0, 9, 80);
    scan("HTDEV:file/#?", 0, 0, 9, 80);
    scan("HTDEV:", 0, 0, 9, 80);
    scan("HTDEV:#?", 0, 0, 12, 80);
    scan("HTDEV:dir/#?", 0, 0, 9, 80);
    scan("HTDEV:dir/x#?", 0, 0, 9, 80);
    scan("HTDEV:d#?/#?b", 0, 0, 9, 80);
    scan("HTDEV:#?/sub/d#?", 0, 0, 9, 80);
    scan("HTDEV:dir", 0, 1, 12, 80);
    scan("HTDEV:dir", APF_DODIR, 0, 12, 80);
    scan("HTDEV:dir/s#?", APF_DODIR, 0, 12, 80);
    scan("HTDEV:d#?", 0, 1, 12, 80);
    scan("HTDEV:dir/#?", 0, 0, 2, 80);
    scan("HTDEV:dir/a", 0, 0, 9, 0);
    scan("HTDEV:dir/sub/d#?", 0, 0, 9, 12);
    scan("HTDEV:link", 0, 0, 9, 80);
    scan("HTDEV:link/a", 0, 0, 9, 80);
    scan("HTDEV:link/#?", 0, 0, 9, 80);
    scan("HTDEV:lost", 0, 0, 9, 80);
    scan("HTDEV:l#?", 0, 0, 9, 80);
    scan("HTDEV:#?/sub", 0, 0, 9, 80);
    scan("HTDEV:d#?/none", 0, 0, 9, 80);
    scan("HTDEV:d#?/none/x#?", 0, 0, 9, 80);
    scan("HTDEV:d#?/a/x#?", 0, 0, 9, 80);
    scan("HTDEV:lost/#?", 0, 0, 9, 80);
    scan("HTDEV:#?t/a", 0, 0, 9, 80);
    scan("HTDEV:f#?/#?", 0, 0, 9, 80);
    scan("HTDEV:dir//f#?", 0, 0, 9, 80);
    scan("HTDEV:l#?", 0, 0, 1, 80);
    scan("HTDEV:dir/", 0, 0, 9, 80);
    scan("HTDEV:dir/a)", 0, 0, 9, 80);
    no_system = 1;
    scan("HTDEV:file", 0, 0, 9, 80);
    no_system = 2;
    scan("HTDEV:file", 0, 0, 9, 80);
    DO(IsFileSystem("HTDEV:"), 0);
    for (no_system = 3; no_system <= 4; no_system++) {
        scan("HTDEV:file", 0, 0, 9, 80);
        scan("HTDEV:#?", 0, 0, 9, 80);
        DO(IsFileSystem("HTDEV:"), 0);
    }
    no_system = 0;
    old = CurrentDir(dir);
    scan("a", 0, 0, 9, 80);
    scan("#?", 0, 0, 9, 80);
    scan("sub/#?", 0, 0, 9, 80);
    scan("/f#?", 0, 0, 9, 80);
    scan(":f#?", 0, 0, 9, 80);
    scan("", 0, 0, 9, 80);
    scan("sub", 0, 1, 9, 80);
    scan("s#?", 0, 1, 9, 80);
    scan("sub", APF_DODIR, 0, 9, 80);
    scan("s#?", APF_DODIR, 0, 9, 80);
    CurrentDir(old);
    no_next = 1;
    scan("HTDEV:#?", 0, 0, 9, 80);
    no_next = 0;
    no_examine = 1;
    scan("HTDEV:file", 0, 0, 9, 80);
    scan("HTDEV:#?", 0, 0, 9, 80);
    no_examine = 0;

    /* ExAll(). */
    all(dir, 500, ED_NAME, NULL, 9);
    all(dir, 500, ED_COMMENT, NULL, 9);
    all(dir, 32, ED_SIZE, NULL, 9);
    all(root, 40, ED_NAME, NULL, 1);
    all(dir, 4, ED_NAME, NULL, 2);
    ParsePatternNoCase("L#?", match, sizeof(match));
    all(root, 500, ED_TYPE, match, 9);
    all(deep, 500, ED_NAME, NULL, 9);
    all(dir, 500, ED_OWNER, NULL, 9);
    all(dir, 500, 8, NULL, 9);
    all(dir, 500, 0, NULL, 9);
    hook.h_Entry = (HOOKFUNC)accept;
    use_hook = 1;
    all(root, 500, ED_TYPE, NULL, 9);
    all(root, 500, ED_TYPE, match, 9);
    all(root, 40, ED_NAME, NULL, 9);
    use_hook = 0;
    no_next = 1;
    all(root, 500, ED_NAME, NULL, 9);
    no_next = 0;
    all_known = 1;
    all(dir, 500, ED_NAME, NULL, 9);
    all(root, 40, ED_NAME, NULL, 9);
    all(root, 40, ED_NAME, NULL, 1);
    end_known = 1;
    all(root, 40, ED_NAME, NULL, 1);

    /* Soft links. */
#define LOOP(call)                                                                 \
    (SetIoErr(77), result = (LONG)(call), error = IoErr(),                         \
     printf("%s: %ld, IoErr %ld, %ld packets\n", #call, result, error, count), count = 0)
    DO(Lock("HTDEV:link", SHARED_LOCK), 'l');
    DO(Lock("HTDEV:link/a", SHARED_LOCK), 'l');
    DO(Lock("HTDEV:away/a", SHARED_LOCK), 'l');
    DO(Lock("HTDEV:dir/sub/up", SHARED_LOCK), 'l');
    DO(Lock("HTDEV:lost", SHARED_LOCK), 'l');
    DO(Lock("HTDEV:loop", SHARED_LOCK), 'l');
    DO((UnLock(Lock("HTDEV:host", SHARED_LOCK)), 0), 0);
    fh = DO(Open("HTDEV:link/a", MODE_OLDFILE), 'p');
    DO(Close(fh), 0);
    DO(Open("HTDEV:loop", MODE_OLDFILE), 'p');
    DO(CreateDir("HTDEV:link/sub"), 'l');
    printf("In a loop:\n");
    LOOP(CreateDir("HTDEV:loop/x"));
    LOOP(DeleteFile("HTDEV:loop/x"));
    LOOP(SetProtection("HTDEV:loop/x", 5));
    LOOP(SetComment("HTDEV:loop/x", "text"));
    LOOP(SetFileDate("HTDEV:loop/x", &when));
    LOOP(SetOwner("HTDEV:loop/x", 7));
    LOOP(MakeLink("HTDEV:loop/x", (LONG)"text", LINK_SOFT));
    DO(DeleteFile("HTDEV:link"), 0);
    DO(DeleteFile("HTDEV:link/a"), 0);
    DO(SetProtection("HTDEV:link/a", 5), 0);
    DO(SetComment("HTDEV:link/a", "text"), 0);
    DO(SetFileDate("HTDEV:link/a", &when), 0);
    DO(SetOwner("HTDEV:link/a", 7), 0);
    DO(Rename("HTDEV:link/a", "HTDEV:dir/b"), 0);
    DO(Rename("HTDEV:dir/b", "HTDEV:link/a"), 0);
    old = CurrentDir(sub);
    DO(Lock("up", SHARED_LOCK), 'l');
    DO(Lock("HTDEV:link/a", SHARED_LOCK), 'l');
    DO(Lock(":link/a", SHARED_LOCK), 'l');
    CurrentDir(old);
    DO(MakeLink("HTDEV:file", (LONG)"any:text", LINK_SOFT), 0);
    DO(MakeLink("HTDEV:link/a", (LONG)"text", LINK_SOFT), 0);
    DO(MakeLink("HTDEV:file", deep, LINK_HARD), 0);
    DO(MakeLink("HTDEV:none", deep, LINK_HARD), 0);
    NAME(ReadLink((struct MsgPort *)port, root, "link/a", buf, 100));
    NAME(ReadLink((struct MsgPort *)port, 0, "HTDEV:link", buf, 4));
    NAME(ReadLink((struct MsgPort *)port, root, "file", buf, 100));

    /* The volume. */
    DO(Info(dir, &info), 0);
    printf("    blocks %ld, node %s\n", info.id_NumBlocks,
           info.id_VolumeNode == MKBADDR(volume) ? "yes" : "no");
    DO(Inhibit("HTDEV:", DOSTRUE), 0);
    DO(Inhibit("HTVOL:dir", 0), 0);
    DO(Format("HTDEV:", "New", 0x444F5303), 0);
    DO(Format("HTDEV:", "bad", 0), 0);
    DO(Relabel("HTVOL:", "New"), 0);
    DO(Relabel("HTVOL:", "bad"), 0);
    DO(AddBuffers("HTDEV:", 5), 0);
    DO(AddBuffers("HTDEV:", 99), 0);

end:
    RemDosEntry(dev);
    RemDosEntry(volume);
    DoPkt((struct MsgPort *)port, ACTION_QUIT, 0, 0, 0, 0, 0);
    printf("done\n");
    return 0;
}

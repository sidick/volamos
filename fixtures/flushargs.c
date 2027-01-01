/* What Flush() does to the arguments of a program, which wait in the buffer of its
 * Input() (issue #796).
 *
 *     flushargs DIR          makes a file in DIR, and starts itself with that as its
 *                            input for each of the letters below
 *     flushargs LETTER ...   does what the letter says, and prints what is read next
 *
 * Built by build_testhandler.sh. */
#include <dos/dos.h>
#include <dos/dosextens.h>
#include <dos/dostags.h>
#include <dos/rdargs.h>
#include <dos/stdio.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <string.h>

static const char letters[] = "nfgGuUltrTRsSewWkb";
static char report[1024];
static struct Task *parent;
static char letter;

static void line(const char *what, LONG result, LONG error)
{
    sprintf(report + strlen(report), "  %s: %ld, IoErr %ld\n", what, result, error);
}

static void flush(BPTR in)
{
    LONG result;
    SetIoErr(77);
    result = Flush(in);
    line("Flush", result, IoErr());
}

static void read_args(void)
{
    LONG args[1] = { 0 };
    struct RDArgs *rd;
    SetIoErr(77);
    rd = ReadArgs("ALL/F", args, NULL);
    sprintf(report + strlen(report), "  ReadArgs: %s, IoErr %ld\n",
            rd ? (args[0] ? (char *)args[0] : "(none)") : "failed", IoErr());
    if (rd)
        FreeArgs(rd);
}

static void test(char what)
{
    BPTR in = Input();
    char text[80];
    LONG i;

    report[0] = 0;
    switch (what) {
    case 'f': flush(in); break;
    case 'g': FGetC(in); flush(in); break;
    case 'G': FGetC(in); FGetC(in); FGetC(in); flush(in); break;
    case 'u': FGetC(in); UnGetC(in, -1); flush(in); break;
    case 'U': FGetC(in); UnGetC(in, 'Z'); flush(in); break;
    case 'l': FGets(in, text, sizeof(text)); flush(in); break;
    case 't': flush(in); flush(in); break;
    case 'r': flush(in); read_args(); break;
    case 'R': read_args(); flush(in); break;
    case 'T': flush(in); read_args(); read_args(); break;
    case 's': line("Seek", Seek(in, 0, OFFSET_CURRENT), 0); break;
    case 'S': FGetC(in); line("Seek", Seek(in, 0, OFFSET_CURRENT), 0); break;
    case 'e': FGetC(in); line("Seek", Seek(in, 11, OFFSET_BEGINNING), 0); break;
    case 'w': FGets(in, text, sizeof(text)); FGetC(in); UnGetC(in, -1);
        line("Seek", Seek(in, 0, OFFSET_CURRENT), 0); break;
    case 'W': FGets(in, text, sizeof(text)); FGetC(in); FGetC(in); UnGetC(in, -1); flush(in); break;
    case 'b': /* the end of the item is put back */
        Flush(in);
        SetVBuf(in, NULL, BUF_NONE, -1);
        line("ReadItem", ReadItem(text, sizeof(text), NULL), 0);
        flush(in);
        break;
    case 'o': { /* a text of its own; not of those that are compared */
        LONG args[1] = { 0 };
        struct RDArgs *own = AllocDosObject(DOS_RDARGS, NULL);
        flush(in);
        own->RDA_Source.CS_Buffer = "own text\n";
        own->RDA_Source.CS_Length = 9;
        if (ReadArgs("ALL/F", args, own))
            FreeArgs(own);
        FreeDosObject(DOS_RDARGS, own);
        break;
    }
    case 'i': FGetC(in); flush(in); return;
    case 'I': flush(in); return;
    case 'x': /* reads no more than the arguments */
        sprintf(report, "  FGets: %.9s\n", (char *)FGets(in, text, sizeof(text)));
        return;
    case 'k': {
        LONG count = Read(in, text, 2);
        text[count > 0 ? count : 0] = 0;
        sprintf(report + strlen(report), "  Read: %ld <%s>\n", count, text);
        flush(in);
        break;
    }
    }
    for (i = 0; i < 2; i++) {
        char *got = (char *)FGets(in, text, sizeof(text));
        if (got && strlen(got) && got[strlen(got) - 1] == '\n')
            got[strlen(got) - 1] = 0;
        sprintf(report + strlen(report), "  FGets: <%s>\n", got ? got : "(none)");
    }
    line("at", Seek(in, 0, OFFSET_CURRENT), 0);
}

static void child(void)
{
    test(letter);
    Forbid();
    Signal(parent, SIGBREAKF_CTRL_E);
}

/* Starts this program for `what`, with the file at `at` as its input, or what is left
 * of it when this one has `read` it. */
static LONG run(char what, const char *from, LONG at, LONG read)
{
    char args[40];
    BPTR seg = LoadSeg("PROGDIR:flushargs"), file, input;

    if (!seg)
        return 0;
    printf("RunCommand %c, %s at %ld\n", what, from, at);
    fflush(stdout);
    file = Open(from, MODE_OLDFILE);
    Seek(file, at, OFFSET_BEGINNING);
    if (read) {
        /* All there is, since a real system reads ahead. */
        while (FGetC(file) >= 0)
            ;
        UnGetC(file, -1);
        UnGetC(file, -1);
    }
    input = SelectInput(file);
    sprintf(args, "%c one two\n", what);
    RunCommand(seg, 8000, args, strlen(args));
    SelectInput(input);
    if (read)
        printf("  the caller's next byte: %ld\n", FGetC(file));
    Close(file);
    UnLoadSeg(seg);
    return 1;
}

int main(int argc, char **argv)
{
    BPTR dir, old, file, old_input;
    LONG i, at;
    struct DosList *own;

    if (argc < 2)
        return 20;
    if (!argv[1][1]) {
        test(argv[1][0]);
        printf("%s", report);
        return 0;
    }
    dir = Lock(argv[1], SHARED_LOCK);
    if (!dir)
        return 20;
    old = CurrentDir(dir);
    file = Open("flushargs.in", MODE_NEWFILE);
    Write(file, "first line\nsecond line\nthird line\nfourth line\n", 46);
    Close(file);
    parent = FindTask(NULL);

    for (at = 0; at <= 23; at += 23)
        for (i = 0; letters[i]; i++)
            if (!run(letters[i], "flushargs.in", at, 0))
                return 20;
    for (i = 0; letters[i]; i++)
        if (!run(letters[i], "NIL:", 0, 0))
            return 20;
    printf("When the caller has read from it\n");
    for (i = 0; letters[i]; i++)
        if (!run(letters[i], "flushargs.in", 0, 1))
            return 20;
    for (i = 0; letters[i]; i++) {
        struct Process *proc;
        printf("CreateNewProc %c\n", letters[i]);
        fflush(stdout);
        file = Open("flushargs.in", MODE_OLDFILE);
        letter = letters[i];
        proc = CreateNewProcTags(NP_Entry, (ULONG)child, NP_Input, file,
                                 NP_CloseInput, FALSE, NP_StackSize, 8000,
                                 NP_Cli, TRUE,
                                 NP_Arguments, (ULONG)"x one two\n", TAG_DONE);
        if (!proc)
            return 20;
        Wait(SIGBREAKF_CTRL_E);
        printf("%s", report);
        Close(file);
    }
    /* What was put back is there again after a command of the caller's own. */
    file = Open("flushargs.in", MODE_OLDFILE);
    old_input = SelectInput(file);
    for (i = 0; i < 3; i++)
        FGetC(file);
    UnGetC(file, -1);
    dir = CurrentDir(Lock("PROGDIR:", SHARED_LOCK));
    printf("System\n");
    fflush(stdout);
    /* With a device of the program's own, volamos runs the command beside it. */
    own = MakeDosEntry("FlushArgs", DLT_DEVICE);
    AddDosEntry(own);
    printf("  %ld\n", SystemTags("flushargs x one two", SYS_Input, file,
                                 SYS_Output, Output(), TAG_DONE));
    RemDosEntry(own);
    FreeDosEntry(own);
    UnLock(CurrentDir(dir));
    for (i = 0; i < 2; i++)
        printf("  the caller's next byte: %ld\n", FGetC(file));
    SelectInput(old_input);
    Close(file);
    DeleteFile("flushargs.in");
    CurrentDir(old);
    UnLock(dir);
    return 0;
}

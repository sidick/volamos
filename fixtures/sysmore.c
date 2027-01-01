/* The smaller things that the Shell does with a System() or Execute() command (issue #802):
 * redirections of a command that does not run, Run, and a directory as a command.
 *
 * Usage: sysmore SELF TEXTFILE     (SELF is the name of this program for System())
 */
#include <dos/dos.h>
#include <dos/dosextens.h>
#include <dos/dostags.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void make(const char *name, const char *text)
{
    BPTR f = Open((STRPTR)name, MODE_NEWFILE);

    if (f) {
        Write(f, (APTR)text, strlen(text));
        Close(f);
    }
}

static void show(const char *name)
{
    char text[400];
    BPTR f = Open((STRPTR)name, MODE_OLDFILE);
    long n;

    if (!f)
        return;
    n = Read(f, text, sizeof text - 1);
    Close(f);
    DeleteFile((STRPTR)name);
    text[n > 0 ? n : 0] = 0;
    printf("%s has <%s>\n", name, text);
}

static void where(const char *who)
{
    char dir[200] = "?";
    BPTR lock = CurrentDir(0);

    CurrentDir(lock);
    NameFromLock(lock, (STRPTR)dir, sizeof dir);
    printf("%s is in %s\n", who, dir);
}

static const char *kind(BPTR handle)
{
    struct FileHandle *fh = BADDR(handle);

    return !fh ? "none" : !fh->fh_Type ? "NIL:" : IsInteractive(handle) ? "console" : "file";
}

/* What its streams are, in RAM:log, for a command whose output nobody gets to see. */
static void report(void)
{
    char text[100];
    BPTR f = Open((STRPTR)"RAM:log", MODE_NEWFILE);

    sprintf(text, "input %s, output %s", kind(Input()), kind(Output()));
    if (f) {
        Write(f, text, strlen(text));
        Close(f);
    }
}

/* `*` in a line is this program and `#` the text file. */
static void expand(char *to, const char *from, char **argv)
{
    for (; *from; from++) {
        if (*from == '*' || *from == '#') {
            strcpy(to, argv[*from == '*' ? 1 : 2]);
            to += strlen(to);
        } else
            *to++ = *from;
    }
    *to = 0;
}

static void call(const char *template, char **argv, int wait)
{
    struct TagItem tags[2] = {{SYS_Output, 0}, {TAG_DONE, 0}};
    char line[300];
    long code, error;

    expand(line, template, argv);
    printf("[%s]\n", template);
    fflush(stdout);
    tags[0].ti_Data = Open((STRPTR)"RAM:given", MODE_NEWFILE);
    SetIoErr(77);
    code = SystemTagList((STRPTR)line, tags);
    error = IoErr();
    if (wait)
        Delay(40);
    Close(tags[0].ti_Data);
    printf("result %ld error %ld\n", code, error);
    show("RAM:given");
    show("RAM:line");
    show("RAM:keep");
    show("RAM:log");
    fflush(stdout);
}

static void execute(const char *template, char **argv)
{
    char line[300];
    long code, error;

    expand(line, template, argv);
    printf("[Execute: %s]\n", template);
    fflush(stdout);
    SetIoErr(77);
    code = Execute((STRPTR)line, 0, 0);
    error = IoErr();
    printf("result %ld error %ld\n", code, error);
    show("RAM:log");
    fflush(stdout);
}

int main(int argc, char **argv)
{
    static const char *const redirected[] = {
        "none >RAM:keep",     "none >>RAM:keep", "# >RAM:keep",  "none >RAM:none/x",
        "# >RAM:none/x",      "none <RAM:none",  "RAM: >RAM:keep", "RAM: >RAM:none/x",
        "* ret 10 >>RAM:keep", "none >", "RAM: >",
    };
    static const char *const runs[] = {
        "Run * say a",
        "Run >RAM:line * say a",
        "Run * say a >RAM:line",
        "Run >NIL: * say a >RAM:line",
        "Run >RAM:keep * say a >RAM:line",
        "Run * say a>RAM:line",
        "Run >NIL: * say a",
        "Run <NIL: * say a",
        "Run <# * say a",
        "Run * say a <#",
        "Run <RAM:none * say a",
        "Run >RAM:line +\n* say a",
        "Run >NIL: <NIL: * say a",
        "Run >RAM:line <NIL: * say a",
        "Run * say a <NIL:",
        "Run none",
        "Run >RAM:line none",
        "Run * ret 10",
        "Run * ret 10 >RAM:line",
        "Run",
        "Run >RAM:line",
        "Run >NIL:",
        "Run * say a\n* say b",
        "Run * say a +\n* say b",
        "Run \"* say a\"",
        "Run * say \"a  b\"  c",
        "run * say a",
        "Run RAM:",
    };
    static const char *const dirs[] = {
        "RAM:\n* cd",        "RAM:sub\n* cd",         "RAM:sub extra\n* cd", "\"RAM:sub\"\n* cd",
        "sub\n* cd",         "sub\n/\n* cd",          "RAM:sub >RAM:line\n* cd",
        "RAM:sub/none\n* cd", "RAM:sub\nnone",        "RAM:sub\n* ret 5",    "sub",
        "RAM:sub\n* cd >line",
        "NIL:\n* cd",        ":\n* cd",
    };
    BPTR dir, old;
    int i;

    if (argc > 2 && !strcmp(argv[1], "ret")) {
        SetIoErr(123);
        return atoi(argv[2]);
    }
    if (argc > 2 && !strcmp(argv[1], "say")) {
        report();
        for (i = 2; i < argc; i++)
            printf("<%s>", argv[i]);
        printf(" from CLI %ld\n", ((struct Process *)FindTask(0))->pr_TaskNum);
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "cd")) {
        where("command");
        return 0;
    }
    if (argc != 3)
        return 20;
    for (i = 0; i < (int)(sizeof redirected / sizeof *redirected); i++) {
        make("RAM:keep", "old");
        call(redirected[i], argv, 0);
    }
    for (i = 0; i < (int)(sizeof runs / sizeof *runs); i++)
        call(runs[i], argv, 1);
    dir = CreateDir((STRPTR)"RAM:sub");
    if (dir)
        UnLock(dir);
    old = CurrentDir(Lock((STRPTR)"RAM:", SHARED_LOCK));
    for (i = 0; i < (int)(sizeof dirs / sizeof *dirs); i++) {
        call(dirs[i], argv, 0);
        show("RAM:sub/line");
    }
    where("caller");
    UnLock(CurrentDir(old));
    DeleteFile((STRPTR)"RAM:sub");
    execute("* say hello", argv);
    execute("none", argv);
    execute("* ret 20", argv);
    return 0;
}

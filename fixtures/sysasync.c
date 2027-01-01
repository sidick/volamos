/* NP_ExitCode and the handles given to SystemTagList(), asynchronous and not, for
 * commands that run, fail or are not there (issue #802).
 *
 * Usage: sysasync SELF TEXTFILE     (SELF is the name of this program for System())
 */
#include <dos/dos.h>
#include <dos/dostags.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static volatile long calls, last_code, last_data, other_task;
static struct Task *volatile caller;

static void at_exit(register long code __asm("d0"), register long data __asm("d1"))
{
    calls++;
    last_code = code;
    last_data = data;
    other_task = FindTask(NULL) != caller;
}

static void show(const char *name)
{
    char text[300];
    BPTR f = Open((STRPTR)name, MODE_OLDFILE);
    long n;

    if (!f)
        return;
    n = Read(f, text, sizeof text - 1);
    Close(f);
    text[n > 0 ? n : 0] = 0;
    printf("%s has <%s>\n", name, text);
}

/* Whether nobody has it open. */
static int is_closed(const char *name)
{
    BPTR lock = Lock((STRPTR)name, EXCLUSIVE_LOCK);

    UnLock(lock);
    return lock != 0;
}

static void call(int asynch, const char *line)
{
    struct TagItem tags[7];
    BPTR in = Open((STRPTR)"RAM:in", MODE_NEWFILE), out;
    long code, error, before;
    int i;

    Write(in, (APTR)"input\n", 6);
    Close(in);
    in = Open((STRPTR)"RAM:in", MODE_OLDFILE);
    out = Open((STRPTR)"RAM:out", MODE_NEWFILE);
    tags[0].ti_Tag = SYS_Asynch;
    tags[0].ti_Data = asynch;
    tags[1].ti_Tag = SYS_Input;
    tags[1].ti_Data = in;
    tags[2].ti_Tag = SYS_Output;
    tags[2].ti_Data = out;
    tags[3].ti_Tag = NP_ExitCode;
    tags[3].ti_Data = (ULONG)at_exit;
    tags[4].ti_Tag = NP_ExitData;
    tags[4].ti_Data = 1000;
    tags[5].ti_Tag = TAG_DONE;
    calls = last_code = last_data = other_task = 0;
    printf("[%s: %s]\n", asynch ? "asynch" : "synch", line);
    fflush(stdout);
    SetIoErr(77);
    code = SystemTagList((STRPTR)line, tags);
    error = IoErr();
    before = calls;
    for (i = 0; i < 100 && (!calls || i < 10); i++)
        Delay(2);
    printf("result %ld error %ld\n", code, error);
    printf("exit: %ld calls", (long)calls);
    if (calls)
        printf(", code %ld data %ld, in %s", (long)last_code, (long)last_data,
               other_task ? "another task" : "the caller");
    if (!asynch)
        printf(", %ld by the end of the call", before);
    printf("\nclosed: input %d output %d\n", is_closed("RAM:in"), is_closed("RAM:out"));
    if (!asynch || code == -1) {
        Close(in);
        Close(out);
    }
    show("RAM:out");
    fflush(stdout);
}

int main(int argc, char **argv)
{
    /* `*` is this program and `#` the text file. */
    static const char *const lines[] = {
        "* ret 0", "* ret 5",         "* ret 10",         "* ret -1",          "none",
        "#",       "",                "; nothing",        "* ret 0\n* ret 5",  "* ret 10\n* ret 0",
        "none\n* ret 0", "* ret 0 >none/x", "* ret 0 >RAM:line", "Run * ret 5",
    };
    char line[200];
    const char *from;
    int asynch, i;

    if (argc == 3 && !strcmp(argv[1], "ret")) {
        SetIoErr(0);
        printf("ret %s\n", argv[2]);
        fflush(stdout);
        SetIoErr(123);
        return atoi(argv[2]);
    }
    if (argc != 3)
        return 20;
    caller = FindTask(NULL);
    for (asynch = 1; asynch >= 0; asynch--)
        for (i = 0; i < (int)(sizeof lines / sizeof *lines); i++) {
            char *to = line;
            for (from = lines[i]; *from; from++)
                if (*from == '*' || *from == '#') {
                    strcpy(to, *from == '*' ? argv[1] : argv[2]);
                    to += strlen(to);
                } else
                    *to++ = *from;
            *to = 0;
            call(asynch, line);
        }
    return 0;
}

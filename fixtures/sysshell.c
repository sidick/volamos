/* What the process that runs the commands of SystemTagList() is to others (issue
 * #802): breaks sent to its CLI number, the stack of an exit routine, a tag list that
 * the exit routine changes, and an input that the caller goes on reading.
 *
 * Usage: sysshell SELF [more]     (SELF is the name of this program for System())
 *
 * `more` adds what a real Kickstart 3.1 cannot do: a break before the process has
 * started leaves it there for good, and the calls on the shared input do not come back.
 */
#include <dos/dos.h>
#include <dos/dosextens.h>
#include <dos/dostags.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <string.h>

static struct TagItem tags[6];
static volatile long calls, room;

static void at_exit(register long code __asm("d0"), register long data __asm("d1"))
{
    char here;

    calls++;
    room = &here - (char *)FindTask(NULL)->tc_SPLower;
    /* NP_ExitCode, for the next call. */
    tags[1].ti_Data = 0;
}

static void show(const char *name)
{
    char text[300];
    BPTR f = Open((STRPTR)name, MODE_OLDFILE);
    long n;

    if (!f) {
        printf("%s is not there, or open\n", name);
        return;
    }
    n = Read(f, text, sizeof text - 1);
    Close(f);
    text[n > 0 ? n : 0] = 0;
    printf("%s has <%s>\n", name, text);
}

static struct Process *last_cli(long *number)
{
    struct Process *last = NULL;
    long i, max = MaxCli();

    for (i = 1; i <= max; i++) {
        struct Process *process = FindCliProc(i);

        if (process) {
            last = process;
            *number = i;
        }
    }
    return last;
}

static void breaks(const char *self, int late, int old)
{
    char line[100];
    struct Process *process;
    long number = 0;

    printf("[break %s%s]\n", late ? "later" : "at once", old ? ", process found before" : "");
    sprintf(line, "%s wait", self);
    tags[0].ti_Tag = SYS_Asynch;
    tags[0].ti_Data = TRUE;
    tags[1].ti_Tag = SYS_Input;
    tags[1].ti_Data = Open((STRPTR)"NIL:", MODE_OLDFILE);
    tags[2].ti_Tag = SYS_Output;
    tags[2].ti_Data = Open((STRPTR)"RAM:out", MODE_NEWFILE);
    tags[3].ti_Tag = TAG_DONE;
    SystemTagList((STRPTR)line, tags);
    process = last_cli(&number);
    if (late)
        Delay(25);
    if (!old)
        process = last_cli(&number);
    if (process == (struct Process *)FindTask(NULL))
        printf("no other process\n");
    else
        Signal(&process->pr_Task, SIGBREAKF_CTRL_C);
    Delay(150);
    show("RAM:out");
}

int main(int argc, char **argv)
{
    char line[200];
    BPTR in, was;
    long a, b, c, d, e, f, code;

    if (argc == 2 && !strcmp(argv[1], "wait")) {
        int i;

        printf("waiting\n");
        for (i = 0; i < 50; i++) {
            if (SetSignal(0, SIGBREAKF_CTRL_C) & SIGBREAKF_CTRL_C) {
                printf("break\n");
                return 0;
            }
            Delay(2);
        }
        printf("no break\n");
        return 0;
    }
    if (argc == 2 && !strcmp(argv[1], "say")) {
        PutStr((STRPTR)"ran\n");
        return 0;
    }
    if (argc != 2 && argc != 3)
        return 20;

    breaks(argv[1], 1, 0);
    breaks(argv[1], 1, 1);

    printf("[the exit routine changes the tags]\n");
    sprintf(line, "%s say\n%s say", argv[1], argv[1]);
    tags[0].ti_Tag = SYS_Output;
    tags[0].ti_Data = Open((STRPTR)"RAM:out", MODE_NEWFILE);
    tags[1].ti_Tag = NP_ExitCode;
    tags[1].ti_Data = (ULONG)at_exit;
    tags[2].ti_Tag = TAG_DONE;
    code = SystemTagList((STRPTR)line, tags);
    Close(tags[0].ti_Data);
    printf("code %ld calls %ld\n", code, calls);
    show("RAM:out");
    if (argc == 2)
        return 0;
    breaks(argv[1], 0, 0);
    /* 3163 bytes on a real 3.1, whatever the caller has. */
    printf("its stack is %s\n", room > 8000 ? "over 8000" : "small");

    printf("[reading on]\n");
    in = Open((STRPTR)"RAM:in", MODE_NEWFILE);
    Write(in, (APTR)"ABCDEFGH", 8);
    Close(in);
    in = Open((STRPTR)"RAM:in", MODE_OLDFILE);
    was = SelectInput(in);
    sprintf(line, "%s wait", argv[1]);
    tags[0].ti_Tag = SYS_Asynch;
    tags[0].ti_Data = TRUE;
    tags[1].ti_Tag = SYS_Output;
    tags[1].ti_Data = Open((STRPTR)"RAM:out", MODE_NEWFILE);
    a = FGetC(in);
    UnGetC(in, 'Z');
    SystemTagList((STRPTR)line, tags);
    Delay(10);
    b = FGetC(in);
    c = FGetC(in);
    d = FGetC(in);
    UnGetC(in, 'Y');
    Delay(150);
    e = FGetC(in);
    f = FGetC(in);
    SelectInput(was);
    Close(in);
    printf("%c %c%c%c %c%c\n", (int)a, (int)b, (int)c, (int)d, (int)e, (int)f);
    return 0;
}

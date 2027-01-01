/* A synchronous System() command, with its output to NIL: so that it is a process of
 * the same run, that crashes, waits for ever, or gets Ctrl-C (issue #799).
 *
 * Usage: sysfail SELF MODE     (SELF is the name of this program for System())
 */
#include <dos/dos.h>
#include <dos/dostags.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <string.h>

static int command(const char *mode)
{
    int i;

    if (!strcmp(mode, "illegal"))
        __asm volatile("illegal");
    if (!strcmp(mode, "jump"))
        ((void (*)(void))0x7ffffff0)();
    if (!strcmp(mode, "wait"))
        Wait(SIGBREAKF_CTRL_E);
    if (!strcmp(mode, "break"))
        for (i = 0; i < 500; i++) {
            if (CheckSignal(SIGBREAKF_CTRL_C))
                return 5;
            Delay(1);
        }
    PutStr((STRPTR)"hello\n");
    return 0;
}

int main(int argc, char **argv)
{
    char line[200];
    struct TagItem tags[] = {{SYS_Output, 0}, {TAG_DONE, 0}};
    BPTR nil = Open((STRPTR)"NIL:", MODE_NEWFILE);
    long code, error;

    if (argc != 3)
        return 20;
    if (!strcmp(argv[1], "run"))
        return command(argv[2]);
    sprintf(line, "%s run %s", argv[1], argv[2]);
    printf("start\n");
    fflush(stdout);
    tags[0].ti_Data = strcmp(argv[2], "input") ? nil : Input();
    code = SystemTagList((STRPTR)line, tags);
    error = IoErr();
    printf("code %ld error %ld break %d\n", code, error, CheckSignal(SIGBREAKF_CTRL_C) != 0);
    Close(nil);
    return 0;
}

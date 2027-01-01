/* Strings of several lines given to System() and Execute() (issue #799): which return
 * code ends them, how often NP_ExitCode is called, and a string without a command.
 * As `syslines ret N` it only says so and returns N.
 *
 * Measured on Kickstart 3.1 (40.68), which also prints the Shell's own messages:
 * 9 goes on to the next line, 10 and -1 do not; the exit routine is called once,
 * always with 0.
 *
 * Usage: syslines SELF TEXTFILE
 */
#include <dos/dos.h>
#include <dos/dostags.h>
#include <proto/dos.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static volatile long calls, last;

static void at_exit(register long code __asm("d0"), register long data __asm("d1"))
{
    calls++;
    last = code + data;
}

static void sys(const char *title, const char *fmt, const char *a, const char *b, int hook)
{
    char line[200];
    struct TagItem tags[] = {{NP_ExitCode, (ULONG)at_exit}, {NP_ExitData, 1000}, {TAG_DONE, 0}};
    long code;

    sprintf(line, fmt, a, b);
    calls = last = 0;
    printf("[%s]\n", title);
    fflush(stdout);
    code = SystemTagList((STRPTR)line, hook ? tags : NULL);
    printf("code %ld", code);
    if (hook)
        printf(" calls %ld last %ld", calls, last);
    printf("\n");
    fflush(stdout);
}

int main(int argc, char **argv)
{
    const char *self = argv[1];
    BPTR file;

    if (argc == 3 && !strcmp(argv[1], "ret")) {
        printf("ret %s\n", argv[2]);
        return atoi(argv[2]);
    }
    if (argc != 3)
        return 20;
    sys("9", "%s ret 9\n%s ret 0", self, self, 0);
    sys("10", "%s ret 10\n%s ret 0", self, self, 0);
    sys("-1", "%s ret -1\n%s ret 0", self, self, 0);
    sys("not a program", "%s\n%s ret 0", argv[2], self, 0);
    sys("exit code of two", "%s ret 3 >RAM:x\n%s ret 4 >RAM:x", self, self, 1);
    sys("exit code when one fails", "%s ret 20 >RAM:x\n%s ret 4 >RAM:x", self, self, 1);
    sys("exit code of none", "", self, self, 1);
    file = Open((STRPTR)argv[2], MODE_OLDFILE);
    printf("[Execute without a command]\n");
    fflush(stdout);
    printf("%ld\n", (long)Execute((STRPTR)"", file, 0));
    fflush(stdout);
    Close(file);
    printf("none: %ld\n", (long)Execute((STRPTR)"", 0, 0));
    return 0;
}

/* What a synchronous System() command has as its Input() and Output() (issue #799):
 * the caller's own, or SYS_Input and SYS_Output. As `systreams line` it is the
 * command, which prints one line of its input.
 *
 * Usage: systreams SELF     (SELF is the name of this program for System())
 */
#include <dos/dos.h>
#include <dos/dostags.h>
#include <proto/dos.h>
#include <stdio.h>
#include <string.h>

static char command[200];

static BPTR file(const char *name, const char *text)
{
    BPTR f = Open((STRPTR)name, MODE_NEWFILE);

    Write(f, (APTR)text, strlen(text));
    Close(f);
    return Open((STRPTR)name, MODE_OLDFILE);
}

static long sys(ULONG tag, BPTR fh)
{
    struct TagItem tags[] = {{tag, fh}, {TAG_DONE, 0}};

    fflush(stdout);
    return SystemTagList((STRPTR)command, tag ? tags : NULL);
}

static void rest(const char *what, BPTR fh)
{
    char line[80];

    printf("%s position %ld, then", what, (long)Seek(fh, 0, OFFSET_CURRENT));
    if (FGets(fh, (STRPTR)line, sizeof line))
        printf(" %s", line);
    else
        printf(" nothing\n");
    fflush(stdout);
}

static void show(const char *name)
{
    char text[200];
    BPTR f = Open((STRPTR)name, MODE_OLDFILE);
    long n = f ? Read(f, text, sizeof text - 1) : 0;

    Close(f);
    text[n > 0 ? n : 0] = 0;
    printf("%s has: %s\n", name, text);
    fflush(stdout);
}

int main(int argc, char **argv)
{
    static const char lines[] = "one\ntwo\nthree\nfour\n";
    char line[80];
    BPTR f, old;

    if (argc != 2)
        return 20;
    if (!strcmp(argv[1], "line")) {
        /* Straight to the DOS streams, and past the command line. */
        Flush(Input());
        if (FGets(Input(), (STRPTR)line, sizeof line)) {
            PutStr((STRPTR)"read ");
            PutStr((STRPTR)line);
        } else {
            PutStr((STRPTR)"read nothing\n");
        }
        return 0;
    }
    sprintf(command, "%s line", argv[1]);

    printf("[SelectInput]\n");
    f = file("RAM:in", lines);
    old = SelectInput(f);
    printf("code %ld\n", sys(0, 0));
    SelectInput(old);
    rest("caller", f);
    Close(f);

    printf("[SelectInput, a line read before]\n");
    f = file("RAM:in", lines);
    FGets(f, (STRPTR)line, sizeof line);
    old = SelectInput(f);
    printf("code %ld\n", sys(0, 0));
    SelectInput(old);
    rest("caller", f);
    Close(f);

    printf("[SYS_Input]\n");
    f = file("RAM:in", lines);
    printf("code %ld\n", sys(SYS_Input, f));
    rest("caller", f);
    Close(f);

    printf("[SYS_Input NIL:]\n");
    f = Open((STRPTR)"NIL:", MODE_OLDFILE);
    printf("code %ld\n", sys(SYS_Input, f));
    Close(f);

    printf("[SelectOutput]\n");
    fflush(stdout);
    f = file("RAM:in", lines);
    old = SelectInput(f);
    {
        BPTR out = Open((STRPTR)"RAM:out", MODE_NEWFILE);
        BPTR was = SelectOutput(out);
        long code;

        FPuts(out, (STRPTR)"before\n");
        code = sys(0, 0);
        FPuts(out, (STRPTR)"after\n");
        SelectOutput(was);
        Close(out);
        printf("code %ld\n", code);
    }
    SelectInput(old);
    Close(f);
    show("RAM:out");

    printf("[SYS_Output]\n");
    fflush(stdout);
    f = file("RAM:in", lines);
    old = SelectInput(f);
    {
        BPTR out = Open((STRPTR)"RAM:out", MODE_NEWFILE);

        printf("code %ld\n", sys(SYS_Output, out));
        Close(out);
    }
    SelectInput(old);
    Close(f);
    show("RAM:out");
    return 0;
}

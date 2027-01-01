/* What the Shell says, and where, for a System() or Execute() command that cannot be
 * run or fails (issue #802), with the call's result and IoErr().
 *
 * Usage: sysnone SELF TEXTFILE     (SELF is the name of this program for System())
 */
#include <dos/dos.h>
#include <dos/dostags.h>
#include <proto/dos.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum { PLAIN, OUTPUT, SELECT, ERRORS, EXECUTE, EXECUTE_OUTPUT, ASYNCH };
static const char *const ways[] = {"plain",   "SYS_Output",       "SelectOutput", "SYS_Error",
                                   "Execute", "Execute to a file", "SYS_Asynch"};

static void show(const char *name)
{
    char text[300];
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

static void call(int way, const char *line)
{
    struct TagItem tags[3] = {{TAG_DONE, 0}};
    BPTR file = 0, old = 0;
    long code, error;

    printf("[%s: %s]\n", ways[way], line);
    fflush(stdout);
    if (way == OUTPUT || way == SELECT || way == ERRORS || way == EXECUTE_OUTPUT)
        file = Open((STRPTR)"RAM:given", MODE_NEWFILE);
    if (way == OUTPUT || way == ERRORS) {
        tags[0].ti_Tag = way == OUTPUT ? SYS_Output : SYS_Error;
        tags[0].ti_Data = file;
        tags[1].ti_Tag = TAG_DONE;
    }
    if (way == ASYNCH) {
        tags[0].ti_Tag = SYS_Asynch;
        tags[0].ti_Data = TRUE;
        tags[1].ti_Tag = SYS_Output;
        tags[1].ti_Data = Open((STRPTR)"RAM:given", MODE_NEWFILE);
        tags[2].ti_Tag = TAG_DONE;
    }
    if (way == SELECT)
        old = SelectOutput(file);
    SetIoErr(77);
    if (way == EXECUTE || way == EXECUTE_OUTPUT)
        code = Execute((STRPTR)line, 0, file);
    else
        code = SystemTagList((STRPTR)line, tags);
    error = IoErr();
    if (way == SELECT)
        SelectOutput(old);
    if (way == ASYNCH)
        Delay(50);
    if (file)
        Close(file);
    printf("result %ld error %ld\n", code, error);
    show("RAM:given");
    show("RAM:line");
    fflush(stdout);
}

int main(int argc, char **argv)
{
    /* `*` is this program and `#` the text file. */
    static const char *const lines[] = {
        "none a b", "none", "#", "RAM:", "* ret 5", "* ret 10", "* ret -1", "\"none", "RAM:none/x",
    };
    static const char *const redirected[] = {
        "none >RAM:line", "# >RAM:line", "* ret 10 >RAM:line", "* ret 5 >RAM:none/x", "* ret 5 >",
        "* ret 5 <none",
        "* ret -2", "Run >RAM:none/x none", "Run",
    };
    char line[200];
    int i, way;

    if (argc == 3 && !strcmp(argv[1], "ret")) {
        SetIoErr(123);
        return atoi(argv[2]);
    }
    if (argc != 3)
        return 20;
#define MAKE(template)                                                                             \
    sprintf(line, "%s%s",                                                                          \
            (template)[0] == '*' ? argv[1] : (template)[0] == '#' ? argv[2] : "",                  \
            (template) + ((template)[0] == '*' || (template)[0] == '#'))
    for (i = 0; i < (int)(sizeof lines / sizeof *lines); i++) {
        MAKE(lines[i]);
        call(PLAIN, line);
    }
    for (i = 0; i < (int)(sizeof redirected / sizeof *redirected); i++) {
        MAKE(redirected[i]);
        call(PLAIN, line);
    }
    for (way = OUTPUT; way <= ASYNCH; way++)
        for (i = 0; i < 7; i++) {
            if (i == 1 || i == 3)
                continue;
            MAKE(lines[i]);
            call(way, line);
        }
    return 0;
}

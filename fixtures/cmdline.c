/* What a command gets as its arguments for a line given to System(): what was typed,
 * to the last space (issue #799).
 *
 *     cmdline COMMAND      COMMAND prints its arguments (`echoargs`); its output goes in RAM:
 *
 * Built by build_testhandler.sh. */
#include <proto/dos.h>
#include <stdio.h>
#include <string.h>

/* `*` is the command; `~` the file, with another program's output in it. */
static const char *const lines[] = {
    "*", "* ", "* a b", "* a b ", "* a b   ", "* a b\n", "* a b \n", "  *  a   b",
    "* \"a b\"", "* \"a b\" ", "* a b\t", "* a b ; note", "* a b; note", "* a b \\",
    "* a b >~", "* a b>~", "* a b  >~", "* a b >~ ", "* >~ a b", "* >~ a b ", "*>~ a b",
    "* a >~ b", "* a  >~  b", "* >~", "* >~ ",
    "*;a", "* ;a", "* a;b", "* \"a;b\"", "* \"a;b\" ;c", "; * a", "* a >~;b", "* a >~ ;b", "* a >~ b;c",
    "* \"a\">~", "* \"a >~\"", "* a >\"~\" b", "* a >\"~\"b", "* a > ~ b", "* a\t>~\tb",
    "* a >~ >~ b", "* a >~\n", "* a >>~ b", "* a > ~", "* a>b >~ c",
    "* a\n ", "* a >~\n ", "; a\n* b", "* a ; b\n* c", "\n* a", "* \"a\nb\"", "", " ", ";",
    "* a\n* b\n", "* a >~\n* b", "none\n* b",
};

int main(int argc, char **argv)
{
    static char line[200], text[200];
    LONG i;

    for (i = 0; i < sizeof(lines) / sizeof(lines[0]); i++) {
        const char *from;
        char *to = line;
        LONG code, count;
        BPTR file;

        for (from = lines[i]; *from; from++) {
            const char *word = *from == '*' ? argv[1] : *from == '~' ? "RAM:cmdline.out" : NULL;
            if (word) {
                strcpy(to, word);
                to += strlen(word);
            } else
                *to++ = *from;
        }
        *to = 0;
        printf("[");
        for (from = lines[i]; *from; from++)
            printf(*from == '\n' ? "\\n" : *from == '\t' ? "\\t" : "%c", *from);
        printf("]\n");
        fflush(stdout);
        Flush(Output());
        DeleteFile("RAM:cmdline.out");
        code = SystemTagList(line, NULL);
        Flush(Output());
        file = Open("RAM:cmdline.out", MODE_OLDFILE);
        if (file) {
            count = Read(file, text, sizeof(text) - 1);
            text[count < 0 ? 0 : count] = 0;
            Close(file);
            printf("file: %s", text);
        }
        if (code)
            printf("code %ld\n", code);
    }
    DeleteFile("RAM:cmdline.out");
    return 0;
}

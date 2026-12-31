/* pathparts: what FilePart(), PathPart() and AddPart() make of paths, with
 * slashes at the end and colons in odd places among them. */
#include <stdio.h>
#include <string.h>
#include <proto/dos.h>

static void parts(void)
{
    static const char *const names[] = {"", "/", "//", "///", "x", "x/", "x//", "x///", "/x", "/x/", "//x", "x/y", "x/y/", "x/y//", "x//y", "x//y/", ":", ":/", "::", ":x", ":x/", "v:", "v:/", "v://", "v:x", "v:x/", "v:x//", "v:x/y", "v:x/y/", "v:/x", "v:/x/", "x/:", "x:y:z", "x/y:z", "x:y/z:", "a:b:c/d"};
    int i;
    for (i = 0; i < sizeof(names) / sizeof(*names); i++)
        printf("'%s': FilePart %ld PathPart %ld\n", names[i], (long)((char *)FilePart(names[i]) - names[i]), (long)((char *)PathPart(names[i]) - names[i]));
}

static void joined(void)
{
    static const char *const dirs[] = {"", "/", "//", "x", "x/", "x//", "x/y", "x/y/", ":", ":x", "v:", "v:/", "v:x", "v:x/", "v:x/y", "v:x//y", "a:b:c"};
    static const char *const files[] = {"", "f", "/", "/f", "//f", "///f", ":", ":f", ":/f", "w:", "w:f", "f/", "f/g", "f:g:h", "//", "f//g"};
    char text[64];
    int i, j;
    for (i = 0; i < sizeof(dirs) / sizeof(*dirs); i++)
        for (j = 0; j < sizeof(files) / sizeof(*files); j++) {
            LONG ok;
            strcpy(text, dirs[i]);
            SetIoErr(77);
            ok = AddPart(text, files[j], 60);
            printf("'%s' + '%s': %ld %ld '%s'\n", dirs[i], files[j], ok, IoErr(), text);
        }
    for (i = 7; i < 13; i++) {
        LONG ok;
        strcpy(text, "v:dir"); SetIoErr(77);
        ok = AddPart(text, "file", i);
        printf("size %d: %ld %ld '%s'\n", i, ok, IoErr(), text);
    }
}

int main(void)
{
    parts();
    joined();
    return 0;
}

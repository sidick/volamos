/* When the buffered reads of dos.library fill the buffer of a file handle, which is
 * when they set IoErr(): it is 77 before each call here. The argument is a directory
 * to make a file in.
 *
 * Built by build_testhandler.sh. */
#include <dos/dos.h>
#include <dos/rdargs.h>
#include <dos/stdio.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <string.h>

#define SIZE 9000

static BPTR file;
static char text[SIZE + 1];

/* Reads `count` bytes, and prints which of them set IoErr(), and to what. */
static void bytes(const char *title, LONG count)
{
    LONG i, shown = 0;
    printf("%s:", title);
    for (i = 0; i < count; i++) {
        LONG byte, error;
        SetIoErr(77);
        byte = FGetC(file);
        error = IoErr();
        if (error != 77 && shown++ < 12)
            printf(" %ld", i);
        if (error != 77 && error != 0)
            printf("(%ld)", error);
        if (byte < 0) {
            printf(" end at %ld", i);
            break;
        }
    }
    printf("; %ld\n", shown);
}

#define NUMBER(call) do { \
        LONG result_, error_; \
        SetIoErr(77); \
        result_ = (LONG)(call); \
        error_ = IoErr(); \
        printf("  %s: %ld, IoErr %ld\n", #call, result_, error_); \
    } while (0)

static void again(LONG position)
{
    Seek(file, position, OFFSET_BEGINNING);
}

int main(int argc, char **argv)
{
    LONG i;
    BPTR more, old, dir = Lock(argv[1], SHARED_LOCK);

    if (!dir)
        return 20;
    old = CurrentDir(dir);
    for (i = 0; i < SIZE; i++)
        text[i] = i % 50 == 49 ? '\n' : 'a' + i % 26;
    file = Open("fills", MODE_NEWFILE);
    Write(file, text, SIZE);
    Close(file);
    file = Open("fills", MODE_OLDFILE);

    bytes("as it is opened", SIZE + 1);
    again(100);
    bytes("after Seek()", 1000);
    Flush(file);
    bytes("after Flush()", 10);
    NUMBER(Read(file, text, 10));
    bytes("after Read()", 10);
    printf("SetVBuf\n");
    again(0);
    NUMBER(SetVBuf(file, NULL, BUF_FULL, 512));
    bytes("512", 2000);
    again(0);
    NUMBER(SetVBuf(file, NULL, BUF_LINE, 1000));
    bytes("line, 1000", 3000);
    again(0);
    NUMBER(SetVBuf(file, NULL, BUF_FULL, 100));
    bytes("100", 1000);
    again(0);
    NUMBER(SetVBuf(file, NULL, BUF_FULL, 300));
    bytes("300", 1000);
    again(0);
    NUMBER(SetVBuf(file, NULL, BUF_NONE, -1));
    bytes("none", 20);
    again(0);
    NUMBER(SetVBuf(file, NULL, BUF_FULL, -1));
    bytes("full, -1", 1000);

    printf("lines and blocks\n");
    Close(file);
    file = Open("fills", MODE_OLDFILE);
    for (i = 0; i < 12; i++)
        NUMBER(FGets(file, text, 200) != 0);
    again(0);
    for (i = 0; i < 6; i++)
        NUMBER(FRead(file, text, 10, 10));
    NUMBER(FRead(file, text, 1, 1000));
    bytes("after FRead()", 500);

    printf("the end\n");
    again(SIZE - 3);
    NUMBER(FGetC(file));
    NUMBER(UnGetC(file, -1));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(UnGetC(file, -1));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(UnGetC(file, 'x'));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(UnGetC(file, -1));
    NUMBER(UnGetC(file, -1));
    NUMBER(FGets(file, text, 20) != 0);
    NUMBER(FGets(file, text, 20) != 0);
    NUMBER(UnGetC(file, -1));
    NUMBER(FRead(file, text, 1, 20));
    NUMBER(FRead(file, text, 1, 20));
    NUMBER(UnGetC(file, -1));
    again(SIZE - 3);
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));

    printf("ReadItem\n");
    again(SIZE - 20);
    SelectInput(file);
    NUMBER(ReadItem(text, 200, NULL));
    NUMBER(FGetC(file));
    NUMBER(ReadItem(text, 200, NULL));
    NUMBER(ReadItem(text, 200, NULL));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    SelectInput(0);
    Close(file);
    file = Open("fills", MODE_NEWFILE);
    Write(file, "word", 4);
    Close(file);
    file = Open("fills", MODE_OLDFILE);
    SelectInput(file);
    NUMBER(ReadItem(text, 200, NULL));
    NUMBER(ReadItem(text, 200, NULL));
    NUMBER(ReadItem(text, 200, NULL));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    printf("Flush\n");
    more = Open("fills", MODE_OLDFILE);
    Seek(more, 0, OFFSET_END);
    NUMBER(ReadItem(text, 200, NULL));
    Write(more, "abcdef", 6);
    NUMBER(Flush(file));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(Flush(file));
    NUMBER(UnGetC(file, -1));
    NUMBER(FGetC(file));
    NUMBER(UnGetC(file, 'x'));
    NUMBER(Flush(file));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(Flush(file));
    NUMBER(UnGetC(file, -1));
    NUMBER(UnGetC(file, 'x'));
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    NUMBER(UnGetC(file, -1));
    Write(more, "gh", 2);
    NUMBER(FGetC(file));
    NUMBER(FGetC(file));
    Close(more);
    SelectInput(0);
    Close(file);
    DeleteFile("fills");
    CurrentDir(old);
    UnLock(dir);
    return 0;
}

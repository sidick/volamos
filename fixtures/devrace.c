/* devrace: two processes open test.device while it is still in its InitFunc
 * (fixtures/testdev_slow, issue #781). Prints "one copy" if they get the same
 * device. With the argument "remove" the first is removed with RemTask() in the
 * middle of the load, and the second has to get the device all the same. */
#include <stdio.h>
#include <dos/dostags.h>
#include <exec/devices.h>
#include <exec/io.h>
#include <proto/dos.h>
#include <proto/exec.h>

static struct Device *volatile bases[2];
static volatile LONG started, done;

static void opener(void)
{
    LONG number = started++;
    struct MsgPort *port = CreateMsgPort();
    struct IOStdReq *io = (struct IOStdReq *)CreateIORequest(port, sizeof(*io));
    if (OpenDevice("test.device", 0, (struct IORequest *)io, 0) == 0)
        bases[number] = io->io_Device;
    Forbid();
    done++;
}

int main(int argc, char **argv)
{
    struct Process *first = CreateNewProcTags(NP_Entry, (ULONG)opener, NP_StackSize, 8000, TAG_DONE);
    LONG wanted = 2, i;
    Delay(5);
    CreateNewProcTags(NP_Entry, (ULONG)opener, NP_StackSize, 8000, TAG_DONE);
    Delay(5);
    if (argc > 1) {
        RemTask(&first->pr_Task);
        wanted = 1;
    }
    for (i = 0; done < wanted && i < 200; i++)
        Delay(1);
    if (argc > 1)
        printf("%s\n", bases[1] ? "the second opened it" : "never opened");
    else
        printf("%s\n", bases[0] && bases[0] == bases[1] ? "one copy" : "two copies");
    return 0;
}

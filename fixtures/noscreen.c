/* What a program with a window does where there is none: it looks at the public
 * screen and its DrawInfo, can't open its window, and asks with requesters and
 * on the console instead. crates/volamos/tests/noscreen_e2e.rs runs it. */
#include <dos/dos.h>
#include <graphics/gfxbase.h>
#include <intuition/intuition.h>
#include <intuition/screens.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <proto/graphics.h>
#include <proto/intuition.h>

struct IntuitionBase *IntuitionBase;
struct GfxBase *GfxBase;

static LONG easy(const char *text, const char *buttons, ULONG *args)
{
	struct EasyStruct es = { sizeof(es), 0, (UBYTE *)"Title", (UBYTE *)text, (UBYTE *)buttons };
	return EasyRequestArgs(NULL, &es, NULL, args);
}

static void look(void)
{
	struct Screen *screen = LockPubScreen(NULL);
	struct DrawInfo *info = GetScreenDrawInfo(screen);
	struct TagItem tags[] = { { WA_PubScreen, (ULONG)screen }, { TAG_DONE, 0 } };
	UWORD i;

	Printf("font %s %ld\n", (ULONG)screen->Font->ta_Name, screen->Font->ta_YSize);
	Printf("info %ld pens %ld depth %ld flags %ld", info->dri_Version, info->dri_NumPens,
	       info->dri_Depth, info->dri_Flags);
	for (i = 0; i <= info->dri_NumPens; i++) Printf(" %lx", info->dri_Pens[i]);
	Printf("\nfont %s %ld default %ld again %ld\n", (ULONG)info->dri_Font->tf_Message.mn_Node.ln_Name,
	       info->dri_Font->tf_YSize, info->dri_Font == GfxBase->DefaultFont,
	       GetScreenDrawInfo(screen) == info);
	Printf("none %ld\n", (LONG)GetScreenDrawInfo(NULL));
	FreeScreenDrawInfo(screen, info);
	CloseFont(GfxBase->DefaultFont); /* not ours to free: stays as it is */
	Printf("still %ld window %ld\n", GfxBase->DefaultFont->tf_YSize,
	       (LONG)OpenWindowTagList(NULL, tags));
	UnlockPubScreen(NULL, screen);
}

int main(void)
{
	static ULONG args[] = { (ULONG)"disk", (ULONG)"Format", (ULONG)"Leave" };
	static struct IntuiText more = { 0, 1, 0, 0, 0, NULL, (UBYTE *)"Really?", NULL };
	static struct IntuiText body = { 0, 1, 0, 0, 0, NULL, (UBYTE *)"Sure?", &more };
	static struct IntuiText yes = { 0, 1, 0, 0, 0, NULL, (UBYTE *)"Yes", NULL };
	static struct IntuiText no = { 0, 1, 0, 0, 0, NULL, (UBYTE *)"No", NULL };
	static struct EasyStruct retry = { sizeof(retry), 0, (UBYTE *)"System", (UBYTE *)"Insert it",
		                           (UBYTE *)"Retry|Skip|Cancel" };
	static struct EasyStruct wait = { sizeof(wait), 0, (UBYTE *)"System", (UBYTE *)"Please wait",
		                          (UBYTE *)"Stop" };
	char line[80];
	struct Window *window;

	IntuitionBase = (struct IntuitionBase *)OpenLibrary((STRPTR)"intuition.library", 37);
	GfxBase = (struct GfxBase *)OpenLibrary((STRPTR)"graphics.library", 37);
	look();
	Flush(Input()); /* the command line, which the Shell leaves there */
	Printf("one %ld\n", easy("The %s", "%s|Ask later|%s", args));
	Printf("name? ");
	Flush(Output());
	Printf("%s", (ULONG)(FGets(Input(), (STRPTR)line, sizeof(line)) ? line : "none\n"));
	Printf("two %ld\n", easy("Two", "Yes|No", NULL));
	Printf("auto %ld\n", (LONG)AutoRequest(NULL, &body, &yes, &no, 0, 0, 200, 50));
	window = BuildEasyRequestArgs(NULL, &retry, 0, NULL);
	Printf("build %ld %ld\n", (LONG)window, SysReqHandler(window, NULL, TRUE));
	FreeSysRequest(window);
	Printf("wait %ld\n", (LONG)BuildEasyRequestArgs(NULL, &wait, 0, NULL));
	Printf("last %ld\n", easy("Last", "Yes|No", NULL));
	CloseLibrary((struct Library *)GfxBase);
	CloseLibrary((struct Library *)IntuitionBase);
	return 0;
}

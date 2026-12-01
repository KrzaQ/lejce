// Asks the user before each tool call: Lejce's "ask" permissions for pi.
// Lejce writes this file where pi runs and passes it with `pi -e <file>`.
// pi's other extensions (a permission classifier, for example) still judge
// each call; this one only adds the user's yes or no.
//
// In RPC mode the question goes out as an `extension_ui_request` (confirm),
// and the program that runs pi answers it.

export default function (pi: any) {
	pi.on("tool_call", async (event: any, ctx: any) => {
		// No one to ask means no: an unasked call must not run.
		if (!ctx.hasUI) return { block: true, reason: "Nobody could approve this tool call." };
		const input = event.input ?? {};
		const detail = typeof input.command === "string" ? input.command : JSON.stringify(input, null, 2);
		const yes = await ctx.ui.confirm(`Allow ${event.toolName}?`, detail, { signal: ctx.signal });
		if (!yes) return { block: true, reason: "The user did not allow this tool call." };
		return undefined;
	});
}

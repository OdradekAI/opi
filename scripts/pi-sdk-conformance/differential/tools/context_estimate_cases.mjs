const cost = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 };

export function fixtureUsage(spec) {
	const { reported, missing, ...fields } = spec;
	const value = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost, ...fields };
	if (!Object.hasOwn(fields, "totalTokens")) delete value.totalTokens;
	for (const key of missing ?? []) delete value[key];
	return value;
}

export function fixtureMessage(fixture, ref) {
	const { contentRef, repeat, toolsAdded, usage: usageRef, ...props } = fixture.messages[ref];
	const result = structuredClone(props);
	if (contentRef) result.content = structuredClone(fixture.content[contentRef]);
	if (repeat) result.content = repeat[0].repeat(repeat[1]);
	if (toolsAdded) result.toolsAdded = toolsAdded.map((key) => fixture.tools[key]);
	if (result.role === "assistant") {
		result.api ??= "openai-completions";
		result.provider ??= "openai";
		result.model ??= "gpt-4o-mini";
		result.stopReason ??= "stop";
		for (const block of result.content) {
			if (block.type === "toolCall") {
				block.arguments = block.argumentsError ? {} : JSON.parse(block.argumentsText);
				delete block.argumentsText;
			}
			if (block.signatureRepeat) {
				block.thinkingSignature = block.signatureRepeat[0].repeat(block.signatureRepeat[1]);
				delete block.signatureRepeat;
			}
		}
	}
	if (usageRef !== null && (usageRef || result.role === "assistant"))
		result.usage = fixtureUsage(fixture.usage[usageRef ?? "unknown"]);
	return result;
}

export function fixtureContext(fixture, id) {
	const { systemPrompt, messages, tools } = fixture.histories[id];
	return {
		systemPrompt, messages: messages.map((ref) => fixtureMessage(fixture, ref)),
		tools: tools?.map((key) => fixture.tools[key]),
	};
}

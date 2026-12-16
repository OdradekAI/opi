import assert from "node:assert/strict";

export async function observeAgent(Agent, models, model, context, options, trace, gate) {
	const { onPayload, onResponse, onProviderStreamEvent, transport, maxRetryDelayMs, thinkingBudgets,
		reasoning, apiKey, signal, ...overrides } = options;
	const tools = gate?.tools ?? trace.currentTools.map((definition) => ({
		...definition, label: definition.name, execute() { throw new Error("fixture history tool must not execute"); },
	}));
	const timeline = trace.timeline;
	const agent = new Agent({
		initialState: { model, tools, thinkingLevel: reasoning ?? "off" },
		onPayload, onResponse, onProviderStreamEvent, transport, maxRetryDelayMs, thinkingBudgets,
		getApiKey: apiKey === undefined ? undefined : async (provider) => {
			assert.equal(provider, model.provider);
			return apiKey;
		},
		async transformContext(messages) {
			timeline.push("transform_context");
			return messages;
		},
		convertToLlm(messages) {
			timeline.push("convert_to_llm");
			return messages;
		},
		streamFn: (record, input, inherited) => models.streamSimple(record, input, { ...inherited, ...overrides }),
	});
	agent.state.messages = context.messages;
	const events = [];
	const before = structuredClone(agent.state.messages);
	agent.subscribe(async (event) => {
		const row = structuredClone(event);
		events.push(row);
		timeline.push("event:" + row.type + (row.type === "message_update" ? ":" + row.assistantMessageEvent.type : ""));
		if (event.type === "agent_start" && signal?.aborted) agent.abort();
		if (gate?.onEvent) await gate.onEvent(event);
	});
	await agent.continue();
	return { events, before, history: agent.state.messages, error: agent.state.errorMessage ?? null };
}

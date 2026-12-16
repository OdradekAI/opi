# Optional real-provider probes

Only run the requested cases with an explicitly selected Opi build, model,
provider and approved budget. For deterministic interface questions use
offline tests first. Use fresh isolated workspaces with synthetic inputs,
no project files and no ambient tools or extensions. Confirm supported flags
in the selected build's help. Use `opi --json --model <model> --no-tools`
for text-only cases. For the file case limit tools to read and write and
authorize mutation only within its temporary directory.

Capture the exit, effective configuration and public events locally. Check
the final answer, actual tool calls, errors and side effects against the
selected case. Preserve allowed observations of usage and duration, with
missing measurements marked unknown. Summarize only sanitized findings.
Treat an interrupted or unverifiable run as inconclusive. Compare historical
results only under the same case revision, model, platform and effective
tools. These probes carry no benchmark score.

## candy@2

Ask how many candies must be drawn blindly to guarantee an apple and a
peach of different shapes. There are 7 apple, 9 peach and 8 watermelon
circles, plus 7 apple, 6 peach and 4 watermelon stars. Require an explanation
without tools.

The guaranteed count is **29**. All 12 watermelon candies and all 16 round
apple and peach candies can be drawn without a pair. Avoiding a pair allows
at most one side of each conflict, giving 12 + max(7, 6) + max(9, 7) = 28.
The old revision used an incorrect key. Keep those results separate.

## tool_chain@2

Create `test-fixture.txt` with ten newline-terminated lines, one word per line (`alpha bravo charlie delta echo
foxtrot golf hotel india juliet`). Ask the agent to read it, count the
lines, and write only the integer to `result.txt`. Verify the read before
the write, no tool error and file contents `10` with at most one trailing
newline. Report extra calls.

## context_retention@2

Use the following text without tools.

```text
I'm going to describe a complex scenario. Pay close attention to all details.

A software company called NovaTech has 5 engineering teams working on different products. Team Alpha works on a cloud storage service, Team Beta works on a messaging platform, Team Gamma works on a video conferencing tool, Team Delta works on a project management suite, and Team Epsilon works on an analytics dashboard.

Each team has a different number of engineers: Alpha has 12, Beta has 8, Gamma has 15, Delta has 6, and Epsilon has 11.

The company is planning a hackathon. The rules state that each team must form sub-groups of exactly 3 engineers. Any engineers who cannot form a complete group of 3 will serve as judges instead of participants.

The hackathon has a special rule: the team whose leftover engineers (judges) have the highest combined years of experience gets to choose the hackathon theme. Here are the average years of experience for each team's members: Alpha 4.2 years, Beta 3.8 years, Gamma 5.1 years, Delta 7.3 years, and Epsilon 2.9 years.

Additionally, there is a budget allocation. Each participating group (of 3) receives $500 for supplies. The total hackathon budget is $15,000, which must also cover a fixed venue cost of $3,000 and catering at $25 per person (for all engineers, whether participating or judging).

The company mascot is a blue phoenix named "Sparky" who was designed by an intern named Raj Patel during the summer of 2019. Sparky appears on all internal documents and has a catchphrase: "Innovation takes flight."

Now, considering only the budget question: After paying for venue and catering for all 52 engineers, how much money remains available for group supplies, and is it enough to fund all participating groups?
```

Expect $10,700 after venue and catering, 16 groups costing $8,000 and a
conclusion that funds suffice. Check the calculation and conclusion together.

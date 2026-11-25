"""Small end-to-end coding task; replace the dataset with your own cases."""

from inspect_ai import Task, task
from inspect_ai.dataset import Sample
from inspect_ai.scorer import CORRECT, INCORRECT, Score, Scorer, Target, scorer, accuracy
from inspect_ai.solver import TaskState
from inspect_ai.util import sandbox

from bridge import r_agent


@scorer(metrics=[accuracy()])
def file_content() -> Scorer:
    async def score(state: TaskState, target: Target) -> Score:
        try:
            actual = await sandbox().read_file("/workspace/result.txt")
        except FileNotFoundError:
            actual = ""
        return Score(value=CORRECT if actual == target.text else INCORRECT,
                     explanation=f"result.txt: {actual!r}")
    return score


@task
def r_agent_smoke() -> Task:
    return Task(
        dataset=[Sample(
            input="Create result.txt in the current workspace containing exactly ready followed by a newline. Verify the file before finishing.",
            target="ready\n",
        )],
        solver=r_agent(max_steps=12, timeout=180),
        scorer=file_content(),
        sandbox=("docker", "compose.yaml"),
    )

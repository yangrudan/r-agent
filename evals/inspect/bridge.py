"""Run the real r-agent CLI behind Inspect's sandbox model bridge."""

from inspect_ai.agent import Agent, AgentState, agent, sandbox_agent_bridge
from inspect_ai.model import user_prompt
from inspect_ai.util import sandbox


@agent
def r_agent(max_steps: int = 32, timeout: int = 600) -> Agent:
    """Evaluate r-agent with the model selected by ``inspect eval --model``.

    The CLI and its writable workspace live inside the per-sample Docker sandbox.
    The local launcher answers r-agent's tool approvals only inside that sandbox.
    """
    if max_steps < 1 or timeout < 1:
        raise ValueError("max_steps and timeout must be positive")

    async def run(state: AgentState) -> AgentState:
        prompt = user_prompt(state.messages).text
        if not prompt:
            raise ValueError("r-agent requires a text prompt")

        async with sandbox_agent_bridge(state) as bridge:
            # The bridge starts its proxy asynchronously. Wait for its local
            # listener before launching R, or the first request can race it.
            ready = await sandbox().exec(
                cmd=["python3", "-c", (
                    "import socket,time,sys\n"
                    "for _ in range(100):\n"
                    " try:\n"
                    f"  socket.create_connection(('127.0.0.1',{bridge.port}),0.2).close();sys.exit(0)\n"
                    " except OSError: time.sleep(0.1)\n"
                    "sys.exit(1)\n"
                )],
                timeout=15,
                timeout_retry=False,
            )
            if not ready.success:
                raise RuntimeError("Inspect model proxy did not start in sandbox")
            result = await sandbox().exec(
                cmd=[
                    "python3", "/opt/r-agent/run_r_agent.py",
                    "--max-steps", str(max_steps),
                    "--timeout", str(timeout),
                    "--prompt", prompt,
                ],
                env={
                    "MASS_BASE_URL": f"http://localhost:{bridge.port}/v1",
                    "MASS_MODEL": "inspect",
                    "MASS_API_KEY": "inspect-bridge",
                    "R_AGENT_WEB_SEARCH_PROBE": "",
                },
                timeout=timeout + 30,
                timeout_retry=False,
            )
            if not result.success:
                raise RuntimeError(
                    f"r-agent exited {result.returncode}: {result.stdout[-2000:]} {result.stderr[-2000:]}"
                )
            return bridge.state

    return run

FROM ubuntu:24.04
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    bubblewrap ca-certificates python3 && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 10001 agent && mkdir /workspace /opt/r-agent \
    && chown agent:agent /workspace
COPY R /usr/local/bin/R
COPY run_r_agent.py /opt/r-agent/run_r_agent.py
RUN chmod 755 /usr/local/bin/R /opt/r-agent/run_r_agent.py
USER agent
WORKDIR /workspace

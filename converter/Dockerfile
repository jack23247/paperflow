# Paperflow — converter sidecar (internal-only markitdown HTTP wrapper)
#
# Single stage on purpose: every dependency of markitdown[docx,pdf,pptx,xlsx]
# ships manylinux wheels for amd64 and arm64, so no compiler is needed and a
# builder stage would only add churn. The service is internal-only by design:
# no published ports, reachable solely from the backend over the compose
# network.
FROM python:3.12-slim

ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1

WORKDIR /app

# Manifest first: the (heavy) dependency layer survives source-only changes.
COPY requirements.txt ./
RUN pip install --no-cache-dir -r requirements.txt

COPY app.py ./

# Run as an unprivileged user: the service accepts byte streams only and
# writes nothing to disk.
RUN useradd --create-home --shell /usr/sbin/nologin converter
USER converter

EXPOSE 8000

# The image carries no curl; probe with the interpreter that is already there.
HEALTHCHECK --interval=10s --timeout=5s --retries=12 --start-period=20s \
    CMD ["python", "-c", "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8000/health', timeout=4)"]

CMD ["python", "app.py"]

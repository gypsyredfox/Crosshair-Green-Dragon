"""Impede que dados pessoais cheguem ao GitHub.

As palavras procuradas ficam no .env (PERSONAL_WORDS), que o Git ignora, então
este script não guarda nada pessoal.

  python tools/check_personal.py --staged        arquivos preparados para o commit (hook pre-commit)
  python tools/check_personal.py --tracked       todos os arquivos versionados
  python tools/check_personal.py --msg ARQUIVO   uma mensagem de commit (hook commit-msg)
  python tools/check_personal.py ARQUIVO...      qualquer arquivo, binários incluídos (UTF-8 e UTF-16)

Também recusa um e-mail de autor que não seja o endereço noreply do GitHub.
Sai com código 1 quando encontra algo.
"""
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def load_env(path=ROOT / ".env"):
    env = {}
    if path.exists():
        for line in path.read_text(encoding="utf-8").splitlines():
            line = line.strip()
            if line and not line.startswith("#") and "=" in line:
                k, v = line.split("=", 1)
                env[k.strip()] = v.strip()
    base = env.pop("ENV_BASE", None)  # opcional: outro .env com os valores em comum
    return {**load_env(Path(base)), **env} if base else env


def words(env):
    return [w.strip() for w in env.get("PERSONAL_WORDS", "").split(",") if w.strip()]


# Endereço público do autor, no rodapé do programa: tem um pedaço igual ao dos caminhos de pasta que a lista barra.
# Só ele inteiro passa.
PUBLICO = b"https://discord.com/users/1316535684051370056"


def scan(data: bytes, ws):
    low = data.lower().replace(PUBLICO, b"")
    found = []
    for w in ws:
        for enc in (w.lower().encode("utf-8"), w.lower().encode("utf-16-le")):
            if enc and low.find(enc) >= 0:
                found.append(w)
                break
    return found


def git(*args):
    return subprocess.run(["git", *args], cwd=ROOT, capture_output=True, check=True).stdout


def main():
    env = load_env()
    ws = words(env)
    if not ws:
        sys.exit("check_personal: o .env não tem PERSONAL_WORDS (copie o .env.example para .env e preencha)")
    a = sys.argv[1:]
    items = []  # (rótulo, bytes)
    if "--staged" in a or "--tracked" in a:
        if "--staged" in a:
            names = git("diff", "--cached", "--name-only", "--diff-filter=ACMR", "-z").decode("utf-8").split("\0")
            items += [(n, git("show", f":{n}")) for n in names if n]
            email = git("config", "user.email").decode().strip()
            if not email.endswith("@users.noreply.github.com"):
                items.append(("git config user.email (não é o endereço noreply do GitHub)", b"\x00BAD-EMAIL"))
                ws = ws + ["\x00BAD-EMAIL"]
        else:
            names = git("ls-files", "-z").decode("utf-8").split("\0")
            items += [(n, (ROOT / n).read_bytes()) for n in names if n and (ROOT / n).is_file()]
    elif "--msg" in a:
        f = Path(a[a.index("--msg") + 1])
        items.append(("mensagem do commit", f.read_bytes()))
    else:
        items += [(f, Path(f).read_bytes()) for f in a]
    bad = [(label, scan(data, ws)) for label, data in items]
    bad = [(label, hits) for label, hits in bad if hits]
    if bad:
        print("check_personal: BLOQUEADO - dado pessoal encontrado (palavras do .env, valores não exibidos):")
        for label, hits in bad:
            print(f"  {label}: {len(hits)} palavra(s) da lista")
        sys.exit(1)
    print(f"check_personal: limpo ({len(items)} item(ns))")


if __name__ == "__main__":
    main()

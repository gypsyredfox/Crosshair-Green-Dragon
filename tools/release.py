"""Publica uma versão nova do Crosshair Green Dragon como release do GitHub (o atualizador do programa a encontra).

  python tools/release.py 0.1.2 --notes-file .notas/0.1.2.md
  acrescente --dry-run para só compilar e conferir (nada é enviado)
  --sem-testes pula os testes (só quando o PC não pode ser ocupado, como durante um jogo)

As notas aparecem na tela obrigatória de atualização ("O que mudou"): uma linha por item,
começando com "- ". Primeiro em português; depois, uma linha "---en---" e a parte em inglês.

Toda versão publicada é obrigatória para quem já tem o programa.

Lê o .env (ignorado pelo Git, veja .env.example).

Passos: versão no Cargo.toml e no app.rc -> testes -> cargo build --release sem caminhos pessoais ->
procura PERSONAL_WORDS no EXE (para se achar) -> EXE, .sha256 e versao.json em target/dist ->
commit (os hooks conferem de novo), tag, push e release -> baixa a release e confere.
"""
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from check_personal import load_env, scan, words  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
ASSET = "Crosshair-Green-Dragon.exe"  # não mudar: as versões já instaladas procuram este nome
REPO = "Crosshair-Green-Dragon"
NOME = "Crosshair Green Dragon"


def run(cmd, env=None, check=True):
    print("$", " ".join(cmd), flush=True)
    r = subprocess.run(cmd, cwd=ROOT, env=env)
    if check and r.returncode:
        sys.exit(f"falhou ({r.returncode}): {' '.join(cmd[:2])}")
    return r.returncode


def troca(arquivo, regras):
    p = ROOT / arquivo
    with open(p, encoding="utf-8", newline="") as f:
        s = f.read()
    for padrao, novo in regras:
        s, n = re.subn(padrao, novo, s)
        if not n:
            sys.exit(f"não achei a versão em {arquivo}")
    with open(p, "w", encoding="utf-8", newline="") as f:
        f.write(s)


def set_version(v):
    # só a primeira "version =" no começo de linha é a do programa
    p = ROOT / "Cargo.toml"
    with open(p, encoding="utf-8", newline="") as f:
        s = f.read()
    s = re.sub(r'(?m)^version = "[^"]*"', f'version = "{v}"', s, count=1)
    with open(p, "w", encoding="utf-8", newline="") as f:
        f.write(s)
    virgulas = v.replace(".", ",") + ",0"
    troca("assets/app.rc", [
        (r"(FILEVERSION|PRODUCTVERSION) [\d,]+", rf"\g<1> {virgulas}"),
        (r'("(?:File|Product)Version", )"[^"]*"', rf'\g<1>"{v}"'),
    ])


def main():
    a = sys.argv[1:]
    if not a or not re.fullmatch(r"\d+\.\d+\.\d+", a[0]) or "--notes-file" not in a:
        sys.exit(__doc__)
    ver, dry = a[0], "--dry-run" in a
    notes = Path(a[a.index("--notes-file") + 1]).read_text(encoding="utf-8").strip()
    pt, _, en = (x.strip() for x in notes.partition("---en---"))
    if not pt:
        sys.exit("escreva o que mudou: as notas aparecem para todo mundo na tela de atualização")
    env_file = load_env()
    miss = [k for k in ["GH_PUBLISH_ACCOUNT", "GH_DEFAULT_ACCOUNT", "GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL", "PERSONAL_WORDS"] if not env_file.get(k)]
    if miss:
        sys.exit("faltando no .env: " + ", ".join(miss))
    ws = words(env_file)
    if scan(notes.encode("utf-8"), ws):
        sys.exit("as notas da versão têm dado pessoal")
    if re.search(r"(?i)co-authored-by|generated with", notes):
        sys.exit("as notas não podem citar ferramentas nem coautores")

    set_version(ver)
    home = str(Path.home())
    # o rustc usa o último prefixo que casa: do mais geral para o mais específico
    flags = ["-C", "target-feature=+crt-static", f"--remap-path-prefix={home}=C:\\home", f"--remap-path-prefix={home}\\.cargo=C:\\cargo",
             f"--remap-path-prefix={home}\\.rustup=C:\\rustup", f"--remap-path-prefix={ROOT}=C:\\src"]
    env = dict(os.environ, CARGO_ENCODED_RUSTFLAGS="\x1f".join(flags))
    env.setdefault("CARGO_BUILD_JOBS", "4")
    env.pop("CARGO_TARGET_DIR", None)
    if "--sem-testes" in a:
        print("ATENÇÃO: publicado sem rodar os testes (--sem-testes)")
    else:
        run(["cargo", "test", "-q"], env=env)
    run(["cargo", "build", "--release"], env=env)
    exe = ROOT / "target" / "release" / "crosshair-green-dragon.exe"
    data = exe.read_bytes()
    if scan(data, ws):
        sys.exit("o EXE tem dado pessoal; nada foi publicado")
    print("EXE limpo:", len(data), "bytes")

    dist = ROOT / "target" / "dist"
    dist.mkdir(parents=True, exist_ok=True)
    shutil.copy2(exe, dist / ASSET)
    sha = hashlib.sha256(data).hexdigest()
    (dist / f"{ASSET}.sha256").write_text(f"{sha}  {ASSET}\n", encoding="ascii")
    print("sha256", sha)
    # o programa instalado lê este arquivo para saber que existe versão nova
    (dist / "versao.json").write_text(json.dumps({"versao": ver, "notas": pt, "notasEn": en, "sha256": sha, "tamanho": len(data)}, ensure_ascii=False, indent=1), encoding="utf-8")
    if dry:
        print("--dry-run: parei antes do GitHub")
        return

    run(["git", "config", "user.name", env_file["GIT_AUTHOR_NAME"]])
    run(["git", "config", "user.email", env_file["GIT_AUTHOR_EMAIL"]])
    run(["git", "add", "-A"])
    if subprocess.run(["git", "diff", "--cached", "--quiet"], cwd=ROOT).returncode:
        run(["git", "commit", "-q", "-m", f"{NOME} {ver}\n\n{pt}"])
    log = subprocess.run(["git", "log", "--format=%an%n%ae%n%cn%n%B"], cwd=ROOT, capture_output=True, text=True, encoding="utf-8").stdout
    if re.search(r"(?i)co-authored-by|generated with", log):
        sys.exit("algum commit cita um coautor; nada foi enviado")
    run(["git", "tag", f"v{ver}"])
    pub = env_file["GH_PUBLISH_ACCOUNT"]
    run(["gh", "auth", "switch", "-h", "github.com", "-u", pub])
    try:
        run(["git", "push", "-u", "origin", "main"])
        run(["git", "push", "origin", f"v{ver}"])
        run(["gh", "release", "create", f"v{ver}", str(dist / ASSET), str(dist / f"{ASSET}.sha256"), str(dist / "versao.json"),
             "-R", f"{pub}/{REPO}", "--title", f"{NOME} {ver}", "--notes", "\n\n".join(x for x in (pt, en) if x), "--latest"])
        with tempfile.TemporaryDirectory() as t:
            run(["gh", "release", "download", f"v{ver}", "-R", f"{pub}/{REPO}", "-p", ASSET, "-D", t])
            if hashlib.sha256((Path(t) / ASSET).read_bytes()).hexdigest() != sha:
                sys.exit("ATENÇÃO: o EXE publicado não é igual ao compilado")
    finally:
        run(["gh", "auth", "switch", "-h", "github.com", "-u", env_file["GH_DEFAULT_ACCOUNT"]], check=False)
    # só depois de publicado: as cópias deste PC (caminhos separados por |)
    for destino in filter(None, env_file.get("COPY_EXE_TO", "").split("|")):
        try:
            shutil.copy2(exe, destino.strip())
            print("cópia local atualizada")
        except OSError as e:
            print("AVISO: não atualizei uma cópia local (programa aberto?):", e.strerror)
    print(f"publicado: https://github.com/{pub}/{REPO}/releases/tag/v{ver}")


if __name__ == "__main__":
    main()

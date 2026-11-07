const { execFileSync } = require("node:child_process");
const { copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, writeFileSync } = require("node:fs");
const path = require("node:path");

const [manifest, target = "target"] = process.argv.slice(2);
const metadata = JSON.parse(execFileSync("cargo", [
  "metadata", "--locked", "--offline", "--format-version", "1",
  "--filter-platform", "x86_64-pc-windows-msvc",
  ...(manifest ? ["--manifest-path", manifest] : []),
], { encoding: "utf8", maxBuffer: 16 * 1024 * 1024 }));
const graph = new Map(metadata.resolve.nodes.map((node) => [node.id, node.deps]));
const dependencies = new Set();
const pending = [metadata.resolve.root];
while (pending.length) {
  const id = pending.pop();
  if (dependencies.has(id)) continue;
  dependencies.add(id);
  for (const dep of graph.get(id) ?? []) {
    if (dep.dep_kinds.some(({ kind }) => kind !== "dev")) pending.push(dep.pkg);
  }
}
const packages = metadata.packages.filter((pkg) => pkg.source && dependencies.has(pkg.id))
  .sort((left, right) => left.name.localeCompare(right.name) || left.version.localeCompare(right.version));
const sections = packages.map((pkg) => {
  const directory = path.dirname(pkg.manifest_path);
  const files = new Set(readdirSync(directory, { withFileTypes: true })
    .filter((item) => item.isFile() && /^(licen[sc]es?|copying|notice|copyright|unlicense)(?:[._-]|$)/i.test(item.name))
    .map((item) => item.name));
  if (pkg.license_file) files.add(pkg.license_file);
  const notices = [...files].sort().filter((file) => existsSync(path.join(directory, file)))
    .map((file) => file + "\n\n" + readFileSync(path.join(directory, file), "utf8").trim());
  return [pkg.name + " " + pkg.version, pkg.license, pkg.repository, ...notices].filter(Boolean).join("\n\n");
});
const output = path.join(target, "windows-notices");
if (metadata.packages.find((pkg) => pkg.id === metadata.resolve.root)?.name === "lira-native-prototype") {
  const spelling = path.join(path.dirname(metadata.packages.find((pkg) => pkg.id === metadata.resolve.root).manifest_path), "assets", "spelling", "pt-BR");
  sections.push(["Dicionário VERO · Português (Brasil)", ...["SOURCE.md", "license", "MPL-2.0.txt"]
    .map((file) => readFileSync(path.join(spelling, file), "utf8"))].join("\n\n"));
}
mkdirSync(output, { recursive: true });
writeFileSync(path.join(output, "Dependencias-Rust.txt"), [
  "Lira Clean · Licenças e avisos das dependências Rust para Windows x64", ...sections,
].join("\n\n-------------------------------------------------------------------------------\n\n"));


const redistributable = process.env.VCToolsRedistDir;
if (!redistributable) {
  throw new Error("Abra o prompt de ferramentas do Visual Studio para x64 e execute a compilação novamente.");
}
const runtimeDirectory = path.join(redistributable, "x64");
const crt = readdirSync(runtimeDirectory).find((name) => /^Microsoft\.VC\d+\.CRT$/i.test(name));
if (!crt) throw new Error("Biblioteca redistribuível do Visual C++ para x64 indisponível.");
const runtime = path.join(target, "windows-runtime");
mkdirSync(runtime, { recursive: true });
copyFileSync(path.join(runtimeDirectory, crt, "vcruntime140.dll"), path.join(runtime, "vcruntime140.dll"));

import { deepStrictEqual } from 'node:assert'
import {
  chmodSync,
  cpSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { execFileSync } from 'node:child_process'

import { COMPONENT_MODULE_NAMES } from '../dist/worker/componentModules.js'

const root = dirname(dirname(fileURLToPath(import.meta.url)))
const artifacts = resolve(process.argv[2] ?? join(root, 'artifacts'))
const output = resolve(process.argv[3] ?? join(root, 'package-tarballs'))
const workerLicense = join(root, '../monty-runtime/LICENSE')
const jsWorkerLicense = join(root, '../monty-js-runtime/LICENSE')
const runtimeArtifacts = {
  'darwin-x64': 'pypi_files-runtime-macos-x86_64-manylinux',
  'darwin-arm64': 'pypi_files-runtime-macos-aarch64-manylinux',
  'linux-x64-gnu': 'pypi_files-runtime-linux-x86_64-manylinux',
  'linux-x64-musl': 'pypi_files-runtime-linux-x86_64-musllinux_1_1',
  'linux-arm64-gnu': 'pypi_files-runtime-linux-aarch64-manylinux',
  'linux-arm64-musl': 'pypi_files-runtime-linux-aarch64-musllinux_1_1',
  'win32-x64-msvc': 'pypi_files-runtime-windows-x86_64-manylinux',
}
const triples = Object.keys(runtimeArtifacts)

/** Finds exactly one downloaded artifact with the requested basename. */
function findArtifact(name, directory = artifacts) {
  const matches = []
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name)
    if (entry.isDirectory()) {
      matches.push(...findArtifact(name, path))
    } else if (entry.name === name) {
      matches.push(path)
    }
  }
  if (matches.length !== 1) throw new Error(`expected one ${name} in ${artifacts}, found ${matches.length}`)
  return matches[0]
}

/** Extracts a worker executable from a `pydantic-monty-runtime` / `-js-runtime` wheel. */
function extractRuntime(triple, destination, binary, artifactPrefix) {
  const wheelDirectory = join(artifacts, runtimeArtifacts[triple].replace('pypi_files-runtime-', artifactPrefix))
  const wheels = readdirSync(wheelDirectory).filter((name) => /-py3-none-.*\.whl$/.test(name))
  if (wheels.length !== 1)
    throw new Error(`expected one Python-independent runtime wheel in ${wheelDirectory}, found ${wheels.length}`)
  const script = `
import sys, zipfile
wheel, binary, destination = sys.argv[1:]
with zipfile.ZipFile(wheel) as archive:
    matches = [name for name in archive.namelist() if '.data/scripts/' in name and name.endswith('/' + binary)]
    if len(matches) != 1:
        raise RuntimeError(f'expected one {binary} in {wheel}, found {len(matches)}')
    with archive.open(matches[0]) as source, open(destination, 'wb') as target:
        target.write(source.read())
`
  execFileSync('python3', ['-c', script, join(wheelDirectory, wheels[0]), binary, destination])
}

/** Packs a package and verifies its published file set. */
function packAndValidate(directory, archiveName, requiredFiles) {
  const result = JSON.parse(
    execFileSync('npm', ['pack', '--json', '--pack-destination', output], { cwd: directory, encoding: 'utf8' }),
  )[0]
  const files = new Set(result.files.map(({ path }) => path))
  const missing = requiredFiles.filter((path) => !files.has(path))
  if (missing.length > 0) throw new Error(`${result.filename} is missing: ${missing.join(', ')}`)
  renameSync(join(output, result.filename), join(output, archiveName))
  console.log(`packed ${archiveName} (${result.files.length} files)`)
}

if (!existsSync(artifacts)) throw new Error(`artifact directory does not exist: ${artifacts}`)
rmSync(join(root, 'npm'), { recursive: true, force: true })
rmSync(output, { recursive: true, force: true })
mkdirSync(output, { recursive: true })

execFileSync('npx', ['napi', 'create-npm-dirs'], { cwd: root, stdio: 'inherit' })
deepStrictEqual(
  readdirSync(join(root, 'npm'), { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name)
    .sort(),
  [...triples].sort(),
  'napi.targets must match runtimeArtifacts',
)
execFileSync('node', ['scripts/create-platform-packages.mjs'], { cwd: root, stdio: 'inherit' })

for (const triple of triples) {
  const suffix = triple.startsWith('win32') ? '.exe' : ''
  const platformDirectory = join(root, 'npm', triple)
  const addonArtifacts = join(artifacts, `monty-addon-${triple}`)
  cpSync(findArtifact(`monty.${triple}.node`, addonArtifacts), join(platformDirectory, `monty.${triple}.node`))
  // both worker binaries ship next to the addon: `monty` for Python sessions, `monty-js` for JavaScript ones
  const binaries = [
    [`monty${suffix}`, 'pypi_files-runtime-'],
    [`monty-js${suffix}`, 'pypi_files-js-runtime-'],
  ]
  for (const [binary, artifactPrefix] of binaries) {
    const installedBinary = join(platformDirectory, binary)
    extractRuntime(triple, installedBinary, binary, artifactPrefix)
    if (!triple.startsWith('win32')) chmodSync(installedBinary, 0o755)
  }
  // the platform packages ship both workers, so both licence bundles
  writeFileSync(
    join(platformDirectory, 'LICENSE'),
    Buffer.concat([readFileSync(workerLicense), Buffer.from('\n'), readFileSync(jsWorkerLicense)]),
  )
  packAndValidate(platformDirectory, `monty-${triple}.tgz`, [
    'package.json',
    `monty.${triple}.node`,
    ...binaries.map(([binary]) => binary),
    'LICENSE',
  ])
}

const component = join(root, 'dist', 'worker', 'component', 'monty.component.js')
if (!existsSync(component)) throw new Error(`missing wasm component bindings: ${component}`)
const mainDirectory = join(root, 'npm', 'main')
stageMainPackage(mainDirectory)
packAndValidate(mainDirectory, 'monty-main.tgz', [
  'dist/index.js',
  'dist/node.js',
  'dist/shared.js',
  'dist/worker/index.js',
  'dist/worker/index.node.js',
  'dist/worker/component/monty.component.js',
  ...COMPONENT_MODULE_NAMES.map((name) => `dist/worker/component/${name}`),
  'native-addon.js',
  'native-addon.d.ts',
  'LICENSE',
])

/** Stages npm's publishable files with exact platform pins, leaving the development manifest unchanged. */
function stageMainPackage(destination) {
  const manifest = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8'))
  manifest.optionalDependencies = Object.fromEntries(
    triples.map((triple) => {
      const platform = JSON.parse(readFileSync(join(root, 'npm', triple, 'package.json'), 'utf8'))
      if (platform.name !== `${manifest.name}-${triple}` || platform.version !== manifest.version) {
        throw new Error(`npm/${triple}/package.json must identify ${manifest.name}-${triple}@${manifest.version}`)
      }
      return [platform.name, platform.version]
    }),
  )

  const [pack] = JSON.parse(
    execFileSync('npm', ['pack', '--dry-run', '--ignore-scripts', '--json'], { cwd: root, encoding: 'utf8' }),
  )
  for (const { path } of pack.files) {
    const target = join(destination, path)
    mkdirSync(dirname(target), { recursive: true })
    cpSync(join(root, path), target)
  }
  cpSync(workerLicense, join(destination, 'LICENSE'))
  writeFileSync(join(destination, 'package.json'), `${JSON.stringify(manifest, null, 2)}\n`)
}

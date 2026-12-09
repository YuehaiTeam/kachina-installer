import { usePowerShell, $ } from 'zx';
import 'zx/globals';
import crypto from 'crypto';
import path from 'path';
import fs from 'fs-extra';
import { dev } from './utils.mjs';

usePowerShell();
$.verbose = true;

const FIXTURES_DIR = path.resolve('./fixtures');
const V1_DIR = path.join(FIXTURES_DIR, 'test-app-v1');
const V2_DIR = path.join(FIXTURES_DIR, 'test-app-v2');

async function main() {
  console.log(chalk.blue('Preparing test fixtures...'));

  // 清理并创建目录
  await fs.emptyDir(FIXTURES_DIR);
  await fs.ensureDir(V1_DIR);
  await fs.ensureDir(V2_DIR);

  // 创建测试应用文件
  await createAppFiles();

  // 创建配置文件
  await createConfig();

  // 构建完整的安装包流程
  await buildCompletePackages();

  console.log(chalk.green('✓ Test fixtures prepared successfully'));
}

const rnd_100k_1 = crypto.randomBytes(1024 * 300);
const rnd_100k_2 = crypto.randomBytes(1024 * 300);
const rnd_100k_3 = crypto.randomBytes(1024 * 800);
const rnd_100k_4 = crypto.randomBytes(1024 * 1000);
const rnd_100k_5 = crypto.randomBytes(1024 * 1000);
const rnd_100k_6 = crypto.randomBytes(1024 * 500);
const rnd_shared = crypto.randomBytes(1024 * 40);

async function createAppFiles() {
  // app.exe 以 cmd.exe 映像开头，版本标记与数据接在映像之后：shell 只给合法 PE 建快捷方式，
  // 映像之后的数据不影响 PE 解析
  const peImage = await fs.readFile(
    path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'cmd.exe'),
  );

  // === V1 文件 ===
  // app.exe - 主程序
  const appExeV1 = Buffer.concat([
    peImage,
    Buffer.from('APP_V1'), // 版本标记
    rnd_100k_1,
    rnd_100k_2,
    rnd_100k_3,
    rnd_100k_4,
    rnd_100k_5,
  ]);
  await fs.writeFile(path.join(V1_DIR, 'app.exe'), appExeV1);

  // config.json - 应用配置
  await fs.writeJSON(
    path.join(V1_DIR, 'config.json'),
    {
      version: '1.0.0',
      features: ['basic'],
    },
    { spaces: 2 },
  );

  // readme.txt - v1独有文件
  await fs.writeFile(
    path.join(V1_DIR, 'readme.txt'),
    'Test Application v1.0.0\\n',
  );

  // data/assets.dat - 数据文件
  await fs.ensureDir(path.join(V1_DIR, 'data'));
  await fs.writeFile(
    path.join(V1_DIR, 'data/assets.dat'),
    crypto.randomBytes(1024 * 10),
  );

  // data/shared.dat - v1/v2 内容相同，供压缩帧复用
  await fs.writeFile(path.join(V1_DIR, 'data/shared.dat'), rnd_shared);

  await fs.ensureDir(path.join(V1_DIR, 'User'));
  await fs.writeFile(
    path.join(V1_DIR, 'User/settings.json'),
    '{"from":"v1"}\n',
  );
  await fs.ensureDir(path.join(V1_DIR, 'cache'));
  await fs.writeFile(path.join(V1_DIR, 'cache/keep.dat'), 'CACHE_V1');

  // === V2 文件 ===
  // app.exe - 更新的主程序
  const appExeV2 = Buffer.concat([
    peImage,
    Buffer.from('APP_V2'), // 版本标记
    rnd_100k_1, // 保持部分内容相同
    rnd_100k_2,
    rnd_100k_6,
    rnd_100k_4,
    rnd_100k_5, // 其余内容更新
  ]);
  await fs.writeFile(path.join(V2_DIR, 'app.exe'), appExeV2);

  // config.json - 更新的配置
  await fs.writeJSON(
    path.join(V2_DIR, 'config.json'),
    {
      version: '2.0.0',
      features: ['basic', 'advanced'],
    },
    { spaces: 2 },
  );

  // feature.dll - v2新增文件
  await fs.writeFile(
    path.join(V2_DIR, 'feature.dll'),
    crypto.randomBytes(1024 * 30),
  );

  // data/assets.dat - 更新的数据文件
  await fs.ensureDir(path.join(V2_DIR, 'data'));
  await fs.writeFile(
    path.join(V2_DIR, 'data/assets.dat'),
    crypto.randomBytes(1024 * 15),
  );

  // data/shared.dat - 与 v1 内容相同
  await fs.writeFile(path.join(V2_DIR, 'data/shared.dat'), rnd_shared);

  // data/new-assets.dat - v2新增数据
  await fs.writeFile(
    path.join(V2_DIR, 'data/new-assets.dat'),
    crypto.randomBytes(1024 * 5),
  );

  await fs.ensureDir(path.join(V2_DIR, 'User'));
  await fs.writeFile(
    path.join(V2_DIR, 'User/settings.json'),
    '{"from":"v2"}\n',
  );
  await fs.ensureDir(path.join(V2_DIR, 'cache'));
  await fs.writeFile(path.join(V2_DIR, 'cache/keep.dat'), 'CACHE_V2');
  await fs.writeFile(path.join(V2_DIR, 'cache/new.dat'), 'CACHE_NEW_V2');

  console.log(chalk.gray('  App files created'));
}

async function createConfig() {
  // 根据README格式创建正确的配置文件
  const config = {
    source: [
      {
        id: 'local-v1',
        name: 'Local v1',
        uri: 'http://localhost:8080/test-app-v1.exe',
      },
      {
        id: 'local-v2',
        name: 'Local v2',
        uri: 'http://localhost:8080/test-app-v2.exe',
      },
      {
        id: 'dfs2-v2',
        name: 'DFS2 v2',
        uri: 'dfs2+packed+http://localhost:8080/api/TestApp/v2.exe?challenge=1',
        hidden: true,
      },
      {
        id: 'split-v2',
        name: 'Split v2',
        uri: 'http://localhost:8080/split/v2.json',
        hidden: true,
      },
      {
        id: 'stub-v1',
        name: 'Stub plugin v1',
        uri: 'plugin-stub+http://localhost:8080/test-app-v1.exe',
        hidden: true,
      },
    ],
    appName: 'Test Application',
    publisher: 'Test Publisher',
    regName: 'TestApp',
    exeName: 'app.exe',
    uninstallName: 'uninstall.exe',
    updaterName: 'updater.exe',
    programFilesPath: 'TestApp',
    title: 'Test Application',
    description: 'Integration test application',
    windowTitle: 'Test Application Installer',
    uacStrategy: 'prefer-user',
    userDataPath: ['${INSTALL_PATH}/User'],
    ignoreFolderPath: ['${INSTALL_PATH}/cache'],
    extraUninstallPath: ['${INSTALL_PATH}/log'],
  };

  // v1和v2使用相同配置
  await fs.writeJSON(path.join(FIXTURES_DIR, 'kachina.config.json'), config, {
    spaces: 2,
  });
  config['__v2_patch'] = Date.now();
  await fs.writeJSON(
    path.join(FIXTURES_DIR, 'kachina.config.v2.json'),
    config,
    {
      spaces: 2,
    },
  );
  console.log(chalk.gray('  Config files created'));
}

async function buildCompletePackages() {
  if (dev) {
    // merge kachina-builder.exe+kachina-installer.exe to kachina-builder-bundle.exe
    console.log(chalk.gray('  Merging kachina-builder for dev...'));
    const builderExe = path.join('..', 'target', 'debug', 'kachina-builder.exe');
    const installerExe = path.join(
      '..',
      'target',
      'debug',
      'kachina-installer.exe',
    );
    const mergedExe = path.join(
      '..',
      'target',
      'debug',
      'kachina-builder-bundle.exe',
    );
    if (!(await fs.pathExists(builderExe))) {
      throw new Error(
        `kachina-builder not found at ${builderExe}. Please build it first.`,
      );
    }
    if (!(await fs.pathExists(installerExe))) {
      throw new Error(
        `kachina-installer not found at ${installerExe}. Please build it first.`,
      );
    }
    const builderData = await fs.readFile(builderExe);
    const installerData = await fs.readFile(installerExe);
    await fs.writeFile(mergedExe, Buffer.concat([builderData, installerData]));
    console.log(chalk.gray('  Merged kachina-builder for dev'));
  }
  const builderPath = path.join(
    '..',
    'target',
    dev ? 'debug' : 'x86_64-win7-windows-msvc/release',
    'kachina-builder-bundle.exe',
  );
  const iconPath = path.resolve('../resources/icons/icon.ico');
  if (!(await fs.pathExists(iconPath))) {
    throw new Error(`icon not found at ${iconPath}`);
  }

  // 检查builder是否存在
  if (!(await fs.pathExists(builderPath))) {
    throw new Error(
      `kachina-builder not found at ${builderPath}. Please build it first.`,
    );
  }

  // 按照README的正确流程构建

  // === V1 构建流程 ===
  console.log(chalk.gray('  Building v1 updater...'));
  // 步骤2: 构建v1更新器
  await $`& ${builderPath} pack -c ${path.join(FIXTURES_DIR, 'kachina.config.json')} --icon ${iconPath} -o ${path.join(V1_DIR, 'updater.exe')}`;

  console.log(chalk.gray('  Generating v1 metadata...'));
  // 步骤3: 生成v1 metadata
  await $`& ${builderPath} gen -j 2 -i ${V1_DIR} -m ${path.join(FIXTURES_DIR, 'v1-metadata.json')} -o ${path.join(FIXTURES_DIR, 'v1-hashed')} -r TestApp -t 1.0.0 -u ${path.join(V1_DIR, 'updater.exe')}`;

  console.log(chalk.gray('  Building v1 offline package...'));
  // 步骤4: 构建v1离线包
  await $`& ${builderPath} pack -c ${path.join(FIXTURES_DIR, 'kachina.config.json')} -m ${path.join(FIXTURES_DIR, 'v1-metadata.json')} -d ${path.join(FIXTURES_DIR, 'v1-hashed')} --icon ${iconPath} -o ${path.join(FIXTURES_DIR, 'test-app-v1.exe')}`;

  // === V2 构建流程 ===
  console.log(chalk.gray('  Building v2 updater...'));
  // 步骤2: 构建v2更新器
  await $`& ${builderPath} pack -c ${path.join(FIXTURES_DIR, 'kachina.config.v2.json')} --icon ${iconPath} -o ${path.join(V2_DIR, 'updater.exe')}`;

  console.log(chalk.gray('  Generating v2 metadata...'));
  // 步骤3: 生成v2 metadata（-d 用 v1 安装包，同时复用其中的压缩帧）
  const v2Gen = await $`& ${builderPath} gen -j 2 -i ${V2_DIR} -m ${path.join(FIXTURES_DIR, 'v2-metadata.json')} -d ${path.join(FIXTURES_DIR, 'test-app-v1.exe')} -o ${path.join(FIXTURES_DIR, 'v2-hashed')} -r TestApp -t 2.0.0 -u ${path.join(V2_DIR, 'updater.exe')}`;

  // 安装包模式应与目录模式产出相同的 metadata，且确有压缩帧被复用
  const reusedMatch = v2Gen.stdout.match(/Reused (\d+) frames/);
  const reusedCount = reusedMatch ? Number(reusedMatch[1]) : 0;
  if (reusedCount <= 0) {
    throw new Error(`package-mode gen reused no frames: ${v2Gen.stdout}`);
  }
  console.log(chalk.gray(`  Package-mode gen reused ${reusedCount} frames`));

  const dirGenDir = path.join(FIXTURES_DIR, 'v2-gen-dir-check');
  await fs.emptyDir(dirGenDir);
  await $`& ${builderPath} gen -j 2 -i ${V2_DIR} -m ${path.join(dirGenDir, 'v2-metadata.json')} -d ${V1_DIR} -o ${path.join(dirGenDir, 'v2-hashed')} -r TestApp -t 2.0.0 -u ${path.join(V2_DIR, 'updater.exe')}`;
  const packageMeta = await fs.readJson(path.join(FIXTURES_DIR, 'v2-metadata.json'));
  const dirMeta = await fs.readJson(path.join(dirGenDir, 'v2-metadata.json'));
  const canonical = (value) => {
    if (Array.isArray(value)) {
      return value
        .map(canonical)
        .sort((a, b) => JSON.stringify(a).localeCompare(JSON.stringify(b)));
    }
    if (value && typeof value === 'object') {
      return Object.fromEntries(
        Object.keys(value)
          .sort()
          .map((k) => [k, canonical(value[k])]),
      );
    }
    return value;
  };
  for (const key of ['hashed', 'patches', 'deletes', 'packing_info']) {
    const a = JSON.stringify(canonical(packageMeta[key] ?? null));
    const b = JSON.stringify(canonical(dirMeta[key] ?? null));
    if (a !== b) {
      throw new Error(
        `metadata ${key} differs between package-mode and dir-mode gen\npackage: ${a}\ndir: ${b}`,
      );
    }
  }
  await fs.remove(dirGenDir);
  console.log(chalk.gray('  Package-mode and dir-mode metadata are identical'));

  console.log(chalk.gray('  Building v2 offline package...'));
  // 步骤4: 构建v2离线包
  await $`& ${builderPath} pack -c ${path.join(FIXTURES_DIR, 'kachina.config.v2.json')} -m ${path.join(FIXTURES_DIR, 'v2-metadata.json')} -d ${path.join(FIXTURES_DIR, 'v2-hashed')} --icon ${iconPath} -o ${path.join(FIXTURES_DIR, 'test-app-v2.exe')}`;

  console.log(chalk.gray('  Splitting v2 package...'));
  // 模拟服务端拆包产物：cas/{xxh} + v2.json 由静态 HTTP 直接 serve。
  await $`& ${builderPath} split -i ${path.join(FIXTURES_DIR, 'test-app-v2.exe')} -o ${path.join(FIXTURES_DIR, 'split')} -n v2`;

  console.log(chalk.gray('  All packages built'));
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});

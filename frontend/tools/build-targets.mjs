import { fileURLToPath } from 'node:url';
import { verifyRepositoryImportGraph, renderHumanReport as graphReport } from './verify-import-graph.mjs';
import { verifyBuildDirectory, renderHumanReport as buildReport } from './verify-target-build.mjs';

const targets = process.argv.slice(2);
if (!targets.length || new Set(targets).size !== targets.length || targets.some((target) => !['local', 'public'].includes(target))) {
  console.error('Usage: node tools/build-targets.mjs <local|public> [public|local]');
  process.exitCode = 1;
} else {
  const graph = verifyRepositoryImportGraph();
  console.log(graphReport(graph));
  if (graph.state !== 'PASS') {
    process.exitCode = 1;
  } else {
    const { build } = await import('vite');
    for (const target of targets) {
      const configFile = fileURLToPath(new URL('../vite.' + target + '.config.ts', import.meta.url));
      await build({ configFile });
      const report = verifyBuildDirectory(target);
      console.log(buildReport(report));
      if (report.state !== 'PASS') {
        process.exitCode = 1;
        break;
      }
    }
  }
}

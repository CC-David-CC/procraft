import {mountBinaryStudio} from './binary-studio.mjs';

export function mount(host) {
  const pictures = ['.png', '.jpg', '.jpeg', '.webp', '.gif', '.bmp', '.tif', '.tiff'];
  return mountBinaryStudio(host, {
    name: 'ProCraft',
    extension: '.procraft',
    openExtensions: ['.procraft', '.procreate', '.psd', '.psb', ...pictures],
    imports: pictures,
    multipleProjects: true,
  });
}

import {mountBinaryStudio} from './binary-studio.mjs';

export function mount(host) {
  const pictures = ['.png', '.jpg', '.jpeg', '.webp', '.gif', '.bmp', '.tif', '.tiff'];
  let status;
  const desktop = {
    ...host.desktop,
    updateAccountFileBinding(windowModel, binding) {
      host.desktop.updateAccountFileBinding(windowModel, binding);
      if (status) {
        const fileName = binding.path?.split('/').at(-1);
        status.textContent = fileName ? 'Selected ' + fileName : 'No project selected in Files';
      }
    },
  };
  const studio = mountBinaryStudio({...host, desktop}, {
    name: 'ProCraft',
    extension: '.procraft',
    openExtensions: ['.procraft', '.procreate', '.psd', '.psb', ...pictures],
    imports: pictures,
    multipleProjects: true,
  });
  status = studio.element.querySelector('.binary-studio-status');
  return studio;
}

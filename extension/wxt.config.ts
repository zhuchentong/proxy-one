import { defineConfig } from 'wxt';

// 开发者后台 Package 页公钥（base64 DER）；对应扩展 ID：
// hjdlajoblilabnkgmlfhddnnifnkknfa
const EXTENSION_PUBLIC_KEY =
  'MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAkXL6j5z/ELmCr23H++JQg3k29QKtr/5gir7eJ6mDaiT0i0z+nUTHI75aqpjNvQkro8WwoMWxK+67ggBb6YZkv1oQBMBZYfrMePOQFfxMQRcz0HfwPw5uR0YN8GEhReyPlfO//z2I5CoNDJ2c0tFDpX/y/lVlSVLO/0xhL6h1hHjJ8noUm7ywgxWvIbgjB3+zhvsf/ahy+wg4GtOtF60nPunh2qAnLithGdt2MRx5bopUa07fc+5ztrfBvmFJF9WmU69HNe/5YYzhVDHIf1cs4ds5HZmAtPZl4HRw3PE0pmF4I2WwwebAA34EPtHnWRrMtWNb3rq0GUNjVf+2SHZpLwIDAQAB';

// See https://wxt.dev/api/reference/wxt/interfaces/inlineconfig.html
export default defineConfig({
  modules: ['@wxt-dev/module-vue'],
  manifest: {
    name: 'ProxyOne',
    description: '快速查看并编辑 ProxyOne 转发规则（直连、代理、CF 优选），查看运行状态。',
    permissions: ['nativeMessaging', 'activeTab'],
    key: EXTENSION_PUBLIC_KEY,
    action: {
      default_title: 'ProxyOne',
    },
  },
});

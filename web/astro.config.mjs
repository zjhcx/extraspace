// @ts-check
import { defineConfig } from 'astro/config';
import sitemap from '@astrojs/sitemap';
import starlight from '@astrojs/starlight';
import starlightLlmsTxt from 'starlight-llms-txt';

// https://astro.build/config
export default defineConfig({
	site: 'https://extraspace.zcx.app',
	integrations: [
		starlight({
			plugins: [starlightLlmsTxt()],
			title: 'Extraspace',
			description: '将 Android 平板变成 GNOME Wayland 的真正第二块显示器 — 原生多点触控与摄像头映射',
			logo: {
				src: './src/assets/logo.svg',
				alt: 'Extraspace',
			},
			favicon: '/favicon.svg',
			head: [
				{
					tag: 'script',
					attrs: { type: 'application/ld+json' },
					content: JSON.stringify({
						'@context': 'https://schema.org',
						'@type': 'SoftwareApplication',
						name: 'Extraspace',
						url: 'https://extraspace.zcx.app/',
						description:
							'Turn an Android tablet into a real second monitor for GNOME Wayland — over USB, with native multi-touch and virtual webcam passthrough.',
						applicationCategory: 'UtilitiesApplication',
						operatingSystem: 'Linux (GNOME 46+ Wayland), Android 11+',
						softwareVersion: 'v0.0.3-beta',
						license: 'https://www.gnu.org/licenses/gpl-3.0.html',
						codeRepository: 'https://github.com/zjhcx/extraspace',
						downloadUrl: 'https://github.com/zjhcx/extraspace/releases',
						isBasedOn: 'https://github.com/Tymonoman/extraspace',
						sameAs: ['https://github.com/zjhcx/extraspace'],
						featureList: [
							'Native GNOME 46+ Wayland virtual monitor via mutter D-Bus APIs',
							'Low-latency H.264 hardware encoding (VA-API) with automatic CPU fallback',
							'USB (adb forward) transport with experimental LAN TCP fallback',
							'Native multi-touch input forwarding from Android tablet to GNOME',
							'Android tablet camera passthrough as a Linux virtual webcam (v4l2loopback)',
							'Persistent monitor layout, logical scaling, system tray, and bidirectional power/lock sync',
						],
						offers: {
							'@type': 'Offer',
							price: '0',
							priceCurrency: 'USD',
						},
					}),
				},
			],
			defaultLocale: 'root',
			locales: {
				root: {
					label: '简体中文',
					lang: 'zh-CN',
				},
				en: {
					label: 'English',
					lang: 'en',
				},
			},
			customCss: ['./src/styles/custom.css'],
			social: [
				{
					icon: 'github',
					label: 'GitHub',
					href: 'https://github.com/zjhcx/extraspace',
				},
			],
			editLink: {
				baseUrl: 'https://github.com/zjhcx/extraspace/edit/main/web/',
			},
			sidebar: [
				{
					label: '使用指南',
					translations: { en: 'Guides' },
					items: [
						{
							label: '快速上手',
							translations: { en: 'Getting Started' },
							slug: 'guides/getting-started',
						},
						{
							label: '指标、要求与环境',
							translations: { en: 'Metrics & Requirements' },
							slug: 'guides/specs',
						},
						{
							label: '功能与设置',
							translations: { en: 'Usage & Settings' },
							slug: 'guides/usage',
						},
						{
							label: '常见问题排查',
							translations: { en: 'Troubleshooting' },
							slug: 'guides/troubleshooting',
						},
						{
							label: '与原版对比',
							translations: { en: 'Upstream Comparison' },
							slug: 'guides/comparison',
						},
					],
				},
				{
					label: '架构与原理',
					translations: { en: 'Architecture' },
					items: [
						{
							label: '工作原理',
							translations: { en: 'How It Works' },
							slug: 'architecture/overview',
						},
						{
							label: '工程实践与踩坑记录',
							translations: { en: 'Engineering Notes' },
							slug: 'architecture/engineering-notes',
						},
					],
				},
				{
					label: '参考与开发',
					translations: { en: 'Reference & Development' },
					items: [
						{
							label: '通信协议参考',
							translations: { en: 'Wire Protocol' },
							slug: 'reference/protocol',
						},
						{
							label: '开发与贡献指南',
							translations: { en: 'Development & Contributing' },
							slug: 'reference/development',
						},
					],
				},
			],
		}),
		sitemap({
			i18n: {
				defaultLocale: 'root',
				locales: {
					root: 'zh-CN',
					en: 'en',
				},
			},
		}),
	],
});
